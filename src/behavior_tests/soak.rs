//! netui at work for a long time, and then idle: whether anything piles up, and what drawing costs.
//!
//! netui runs in a process of its own, so that only its part is counted. It has the real loop and
//! the real backends, on the private bus of the test. Its terminal is the real one of ratatui, but
//! writes to nowhere. The test presses keys and looks at the screen, as a user does.
//!
//! By hand, for about 18 minutes, or with `NETUI_SOAK_MINUTES` for more or less work:
//!
//!     cargo test --release soak -- --ignored --nocapture

use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs,
    io::{self, BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicI64, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crossterm::event::{Event, KeyCode, KeyEvent};
use ratatui::{
    Terminal, TerminalOptions, Viewport,
    backend::{Backend, ClearType, CrosstermBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Rect, Size},
};
use rustix::time::{ClockId, clock_gettime};
use tokio::{
    sync::{Mutex, mpsc},
    time::sleep,
};

use super::{
    mock_bus::{
        PrivateBus,
        dns::{MockDns, RunningDns, Setup},
        helper::{MockHelper, RunningHelper, Script},
        iwd::{MockIwd, Radio, RunningIwd, network, station},
        networkd::{MockNetworkd, RunningNetworkd, link},
    },
    session::TIMEOUTS,
};
use crate::{
    app::App,
    backend::bus::{Bus, Timeouts},
    run_app, runtime, start_backends,
};

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

/// Without an event, netui draws nothing. If it drew on every tick, this would be about 17,000.
const IDLE_ALLOCATIONS_PER_SECOND: u64 = 1_500;
/// Of one core, in percent. This is the time that netui has computed, not the time that has passed.
const IDLE_CPU: f64 = 0.5;
/// How many more bytes may be in use after the work than after the warm-up.
const HEAP_GROWTH: i64 = 64 * 1024;
/// The allocator decides about this one, so it only catches the worst.
const RSS_FACTOR: u64 = 2;

const IDLE: Duration = Duration::from_secs(60);
const DEFAULT_MINUTES: u64 = 15;
/// Tokio ends a thread that it has started for reading files after 10 seconds without work.
const QUIET: Duration = Duration::from_secs(12);
/// How long the lowest numbers are looked for after that. netui also works when it is idle.
const SAMPLING: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Counting
// ---------------------------------------------------------------------------

/// The allocator of the system, which counts. For all tests, because a program has only one.
struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

fn count(bytes: i64) {
    ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    LIVE_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

// SAFETY: every call goes to the allocator of the system as it is, and so does its answer.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as i64);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as i64);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size as i64 - layout.size() as i64);
        unsafe { System.realloc(block, layout, size) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        unsafe { System.dealloc(block, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// What a process uses at one moment.
#[derive(Debug, Clone, Copy)]
struct Usage {
    /// Since its start.
    allocations: u64,
    live_bytes: i64,
    rss_kb: u64,
    files: u64,
    threads: u64,
    /// The time that it has computed since its start.
    cpu: Duration,
}

impl Usage {
    fn of_this_process() -> Self {
        let status = fs::read_to_string("/proc/self/status").expect("the state of the process");
        let field = |name: &str| {
            let line = status.lines().find_map(|line| line.strip_prefix(name));
            let number = line.and_then(|line| line.split_whitespace().next());
            number.expect("a field").parse().expect("a number")
        };
        let cpu = clock_gettime(ClockId::ProcessCPUTime);
        Self {
            allocations: ALLOCATIONS.load(Ordering::Relaxed),
            live_bytes: LIVE_BYTES.load(Ordering::Relaxed),
            rss_kb: field("VmRSS:"),
            files: fs::read_dir("/proc/self/fd").expect("open files").count() as u64,
            threads: field("Threads:"),
            cpu: Duration::new(cpu.tv_sec as u64, cpu.tv_nsec as u32),
        }
    }

    fn to_line(self) -> String {
        format!(
            "{} {} {} {} {} {}",
            self.allocations,
            self.live_bytes,
            self.rss_kb,
            self.files,
            self.threads,
            self.cpu.as_micros()
        )
    }

    fn parse(line: &str) -> Self {
        let numbers = line.split(' ').map(|number| number.parse::<i64>());
        let numbers: Vec<i64> = numbers.collect::<Result<_, _>>().expect("numbers");
        let [allocations, live_bytes, rss_kb, files, threads, cpu] = numbers[..] else {
            panic!("not a usage: {line}");
        };
        Self {
            allocations: allocations as u64,
            live_bytes,
            rss_kb: rss_kb as u64,
            files: files as u64,
            threads: threads as u64,
            cpu: Duration::from_micros(cpu as u64),
        }
    }

    /// The lower one of each number that goes up and down.
    fn lowest(self, other: Self) -> Self {
        Self {
            live_bytes: self.live_bytes.min(other.live_bytes),
            rss_kb: self.rss_kb.min(other.rss_kb),
            files: self.files.min(other.files),
            threads: self.threads.min(other.threads),
            ..other
        }
    }
}

// ---------------------------------------------------------------------------
// netui, in the other process
// ---------------------------------------------------------------------------

const BUS: &str = "NETUI_SOAK_BUS";
const DIRECTORY: &str = "NETUI_SOAK_DIRECTORY";
const MINUTES: &str = "NETUI_SOAK_MINUTES";

const WIDTH: u16 = 160;
const HEIGHT: u16 = 45;

const PATIENT: Timeouts = Timeouts {
    authorize: Duration::from_secs(60),
    keep: Duration::from_secs(60),
    ..TIMEOUTS
};

type Shown = Arc<StdMutex<Vec<char>>>;

/// The real backend of ratatui, writing to nowhere, and what it has drawn.
struct Screen {
    terminal: CrosstermBackend<io::Sink>,
    shown: Shown,
}

impl Backend for Screen {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        self.terminal.draw(content.inspect(|(x, y, cell)| {
            let character = cell.symbol().chars().next().unwrap_or(' ');
            shown[usize::from(*y) * usize::from(WIDTH) + usize::from(*x)] = character;
        }))
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.terminal.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.terminal.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(Position::ORIGIN)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.terminal.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.terminal.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.terminal.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        Ok(Size::new(WIDTH, HEIGHT))
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns_rows: Size::new(WIDTH, HEIGHT),
            pixels: Size::ZERO,
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.terminal)
    }
}

/// Does what the test asks for, one line each, until the test has gone.
fn obey(keys: &std_mpsc::Sender<KeyCode>, shown: &Shown) {
    for line in io::stdin().lines() {
        let line = line.expect("a line");
        let press = |key| keys.send(key).expect("a running netui");
        match line.split_once(' ').unwrap_or((&line, "")) {
            ("enter", _) => press(KeyCode::Enter),
            ("esc", _) => press(KeyCode::Esc),
            ("type", text) => text.chars().map(KeyCode::Char).for_each(press),
            ("measure", _) => println!("usage {}", Usage::of_this_process().to_line()),
            ("look", _) => {
                let shown = shown.lock().unwrap_or_else(PoisonError::into_inner).clone();
                for row in shown.chunks(usize::from(WIDTH)) {
                    println!("row {}", String::from_iter(row));
                }
                println!("end");
            }
            _ => panic!("what is {line:?}?"),
        }
    }
    std::process::exit(1);
}

/// Not a test. [`netui_does_not_grow`] starts this one in another process.
#[test]
#[ignore = "part of another test"]
fn soaked_netui_in_a_process_of_its_own() {
    let Ok(address) = std::env::var(BUS) else {
        return;
    };
    let directory = std::env::var(DIRECTORY).expect("the directory of the test");
    let shown: Shown = Arc::new(StdMutex::new(vec![' '; usize::from(WIDTH * HEIGHT)]));
    let screen = Screen {
        terminal: CrosstermBackend::new(io::sink()),
        shown: shown.clone(),
    };
    let viewport = Viewport::Fixed(Rect::new(0, 0, WIDTH, HEIGHT));
    let mut terminal =
        Terminal::with_options(screen, TerminalOptions { viewport }).expect("a terminal");
    let (press, keys) = std_mpsc::channel();
    thread::spawn(move || obey(&press, &shown));

    // As in `main`.
    let last_words = runtime().expect("a runtime").block_on(async {
        let mut app = App::new(Bus::at(&address, directory.into(), PATIENT));
        // The log is full from the start, or it would count as growth.
        for number in 0..200 {
            app.add_log(format!(
                "An entry as long as most of the others, number {number}"
            ));
        }
        start_backends(&app);
        let next_key = || {
            let key = keys.try_recv().ok();
            Ok(key.map(|key| Event::Key(KeyEvent::from(key))))
        };
        run_app(&mut terminal, app, next_key).await
    });
    assert_eq!(last_words.expect("a working terminal"), None);
    println!("quit");
}

/// The netui in the other process, as its user sees it.
struct Netui {
    process: Child,
    commands: ChildStdin,
    lines: mpsc::UnboundedReceiver<String>,
}

impl Netui {
    fn start(bus: &PrivateBus) -> Self {
        // Creates the files that netui looks for.
        bus.bus(PATIENT);
        let (address, directory) = bus.location();
        let name = "behavior_tests::soak::soaked_netui_in_a_process_of_its_own";
        let mut process = Command::new(std::env::current_exe().expect("the test program"))
            .args([name, "--exact", "--ignored", "--nocapture"])
            .env(BUS, address)
            .env(DIRECTORY, directory)
            // In case anything looks for the real one.
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent/bus")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("another netui");
        let output = BufReader::new(process.stdout.take().expect("its output"));
        let (sender, lines) = mpsc::unbounded_channel();
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        Self {
            commands: process.stdin.take().expect("its input"),
            process,
            lines,
        }
    }

    fn tell(&mut self, command: &str) {
        writeln!(self.commands, "{command}").expect("a running netui");
    }

    /// The next line that starts with one of `kinds`, and which one that is.
    async fn answer(&mut self, kinds: &[&str]) -> (usize, String) {
        let answer = async {
            loop {
                let line = self.lines.recv().await.expect("a running netui");
                for (index, kind) in kinds.iter().enumerate() {
                    if let Some(rest) = line.strip_prefix(kind) {
                        return (index, rest.trim_start().to_owned());
                    }
                }
            }
        };
        let answer = tokio::time::timeout(Duration::from_secs(10), answer).await;
        answer.expect("an answer of netui")
    }

    async fn measure(&mut self) -> Usage {
        self.tell("measure");
        Usage::parse(&self.answer(&["usage "]).await.1)
    }

    /// Everything that the test has started is over.
    async fn measure_at_rest(&mut self) -> Usage {
        sleep(QUIET).await;
        let started = Instant::now();
        let mut lowest = self.measure().await;
        while started.elapsed() < SAMPLING {
            sleep(Duration::from_millis(200)).await;
            lowest = lowest.lowest(self.measure().await);
        }
        lowest
    }

    async fn screen(&mut self) -> String {
        self.tell("look");
        let mut screen = String::new();
        while let (0, row) = self.answer(&["row ", "end"]).await {
            screen.push_str(&row);
            screen.push('\n');
        }
        screen
    }

    async fn until(&mut self, expected: &str, is_true: impl Fn(&str) -> bool) {
        let started = Instant::now();
        loop {
            let screen = self.screen().await;
            if is_true(&screen) {
                return;
            }
            let is_late = started.elapsed() > Duration::from_secs(20);
            assert!(!is_late, "netui does not show {expected:?}:\n{screen}");
            sleep(Duration::from_millis(30)).await;
        }
    }

    async fn until_shown(&mut self, text: &str) {
        self.until(text, |screen| screen.contains(text)).await;
    }
}

impl Drop for Netui {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

// ---------------------------------------------------------------------------
// The work
// ---------------------------------------------------------------------------

/// netui turns DNS-over-TLS off for this one without a saved profile, and asks whether to keep that.
const NETWORK: &str = "eduroam";
/// Its row in the list.
const ROW: &str = "[Wi-Fi] eduroam ";
const SELECTED: &str = "> [Wi-Fi] eduroam ";
const LINK_THAT_COMES_AND_GOES: i32 = 6;

type Joined = Box<dyn Fn() -> Option<&'static str> + Send>;

/// The system around netui.
struct World {
    netui: Netui,
    /// `None` while it is stopped.
    iwd: Arc<Mutex<Option<RunningIwd>>>,
    joined: Arc<StdMutex<Joined>>,
    networkd: Arc<RunningNetworkd>,
    dns: RunningDns,
    _helper: RunningHelper,
    /// Dropped last.
    bus: PrivateBus,
}

async fn start_iwd(bus: &PrivateBus) -> RunningIwd {
    let others = (1..40).map(|number| {
        let ssid: &'static str = NAMES[number];
        network(ssid, "psk", -5000 - 100 * number as i16)
    });
    let networks = [network(NETWORK, "psk", -4000)].into_iter().chain(others);
    MockIwd::start(bus, vec![station(3, networks.collect())], Vec::new()).await
}

/// The mock wants names that live as long as the program.
static NAMES: [&str; 40] = [
    NETWORK, "net-01", "net-02", "net-03", "net-04", "net-05", "net-06", "net-07", "net-08",
    "net-09", "net-10", "net-11", "net-12", "net-13", "net-14", "net-15", "net-16", "net-17",
    "net-18", "net-19", "net-20", "net-21", "net-22", "net-23", "net-24", "net-25", "net-26",
    "net-27", "net-28", "net-29", "net-30", "net-31", "net-32", "net-33", "net-34", "net-35",
    "net-36", "net-37", "net-38", "net-39",
];

impl World {
    async fn start() -> Self {
        // Not a `dbus-daemon`. It forgets the rules for signals of a service that has gone, and zbus
        // 6.9 then keeps its own side of them for good: 22 KB each time that iwd stops.
        let bus = PrivateBus::start_broker().await;
        bus.set_reachable(&["192.0.2.1"]);
        let iwd = start_iwd(&bus).await;
        let joined: Arc<StdMutex<Joined>> = Arc::new(StdMutex::new(Box::new(iwd.joined(3))));
        let setup = Setup {
            // `networkd` answers for it, because only one can have the name.
            networkd_runs: false,
            ..Setup::default()
        };
        let probe = joined.clone();
        let dns = MockDns::start(&bus, setup, move || probe.lock().expect("a probe")()).await;
        let links = vec![
            link(1, "lo", "loopback").address("127.0.0.1", 8),
            link(2, "eth0", "ether").address("192.0.2.7", 24),
            link(3, "wlan3", "wlan"),
            link(4, "docker0", "ether").kind("bridge"),
            link(5, "veth0", "ether").kind("veth"),
        ];
        let networkd = Arc::new(MockNetworkd::start_with(&bus, links, &dns).await);
        let helper = MockHelper::start(&bus, Script::default(), &dns).await;
        Self {
            netui: Netui::start(&bus),
            iwd: Arc::new(Mutex::new(Some(iwd))),
            joined,
            networkd,
            dns,
            _helper: helper,
            bus,
        }
    }

    /// Both services say all the time that something has changed.
    fn start_signals(&self) -> tokio::task::JoinHandle<()> {
        let (iwd, networkd) = (self.iwd.clone(), self.networkd.clone());
        tokio::spawn(async move {
            for state in ["degraded", "routable"].into_iter().cycle() {
                if let Some(iwd) = &*iwd.lock().await {
                    iwd.repeat_station_state(3).await;
                }
                networkd.set_states(2, state, "carrier").await;
                sleep(Duration::from_millis(100)).await;
            }
        })
    }

    async fn set_radio(&self, joining: Duration) {
        let radio = Radio {
            joining,
            ..Radio::default()
        };
        let iwd = self.iwd.lock().await;
        iwd.as_ref().expect("a running iwd").set_radio(radio);
    }

    async fn select_network(&mut self) {
        let text = "eduroam in the list";
        self.netui.until(text, |screen| screen.contains(ROW)).await;
        if !self.netui.screen().await.contains(SELECTED) {
            self.netui.tell("type j");
        }
        self.netui.until_shown(SELECTED).await;
    }

    /// Everything that a user can do with a network, one after another. In the end all is as before.
    async fn round(&mut self, is_managed: bool) {
        self.dns.change(|setup| setup.managed = is_managed);

        // With a password, and the profile is undone.
        self.netui.tell("enter");
        self.netui.until_shown("Password for eduroam").await;
        self.netui.tell("type correct horse");
        self.netui.tell("enter");
        self.netui.until_shown("Keep this profile?").await;
        assert_eq!(self.dns.mode_in_use(), "no");
        self.netui.tell("type n");
        self.netui.until_shown("Profile undone").await;
        assert_eq!(self.dns.mode_in_use(), "opportunistic");

        self.until_connected(true).await;
        self.netui.tell("enter");
        self.netui
            .until_shown("Disconnect from this network?")
            .await;
        self.netui.tell("type y");
        self.netui.until_shown("Disconnected from eduroam").await;
        self.until_connected(false).await;

        // Canceled on the way.
        self.set_radio(Duration::from_secs(3)).await;
        self.netui.tell("enter");
        self.netui.until_shown("Connecting to eduroam").await;
        self.netui.tell("esc");
        self.netui
            .until_shown("Connection to eduroam canceled")
            .await;
        self.set_radio(Duration::ZERO).await;

        // The profile is kept, and goes with the network.
        self.netui.tell("enter");
        self.netui.until_shown("Keep this profile?").await;
        self.netui.tell("type y");
        self.netui.until_shown("DoT off kept on wlan3").await;
        assert_eq!(self.dns.mode_in_use(), "no");
        self.until_connected(true).await;
        self.netui.tell("type d");
        self.netui.until_shown("Forget this network?").await;
        self.netui.tell("type y");
        self.netui.until_shown("Network eduroam forgotten").await;
        assert_eq!(self.dns.mode_in_use(), "opportunistic");
        self.until_connected(false).await;

        let link = link(LINK_THAT_COMES_AND_GOES, "veth1", "ether").kind("veth");
        self.networkd.plug_in(link).await;
        self.netui.until_shown("veth1").await;
        self.networkd.unplug(LINK_THAT_COMES_AND_GOES).await;
        let is_gone = |screen: &str| !screen.contains("veth1");
        self.netui.until("no veth1", is_gone).await;

        let iwd = self.iwd.lock().await.take().expect("a running iwd");
        iwd.stop().await;
        let is_gone = |screen: &str| !screen.contains(ROW);
        self.netui.until("no networks", is_gone).await;
        let iwd = start_iwd(&self.bus).await;
        *self.joined.lock().expect("a probe") = Box::new(iwd.joined(3));
        *self.iwd.lock().await = Some(iwd);
        self.select_network().await;
    }

    async fn until_connected(&mut self, is_connected: bool) {
        let expected = if is_connected {
            "connected"
        } else {
            "not connected"
        };
        let has_state = |screen: &str| {
            let row = screen.lines().find(|row| row.contains(SELECTED));
            row.is_some_and(|row| row.contains(" connected") == is_connected)
        };
        self.netui.until(expected, has_state).await;
    }

    /// With networkd, and without it.
    async fn full_round(&mut self) {
        self.round(true).await;
        self.round(false).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes 18 minutes, see the top of this file"]
async fn netui_does_not_grow() {
    let minutes = std::env::var(MINUTES).map(|text| text.parse().expect("minutes"));
    let work = Duration::from_secs(60 * minutes.unwrap_or(DEFAULT_MINUTES));
    let mut world = World::start().await;
    world.select_network().await;

    sleep(Duration::from_secs(5)).await;
    let before = world.netui.measure().await;
    let started = Instant::now();
    sleep(IDLE).await;
    let after = world.netui.measure().await;
    let elapsed = started.elapsed().as_secs_f64();
    let allocations = ((after.allocations - before.allocations) as f64 / elapsed) as u64;
    let cpu = 100.0 * (after.cpu - before.cpu).as_secs_f64() / elapsed;
    println!("idle: {allocations} allocations per second, {cpu:.2} % CPU, {after:?}");

    let signals = world.start_signals();
    world.full_round().await;
    signals.abort();
    let base = world.netui.measure_at_rest().await;
    println!("after the warm-up: {base:?}");

    let signals = world.start_signals();
    let started = Instant::now();
    let mut rounds = 0;
    while started.elapsed() < work {
        world.full_round().await;
        rounds += 1;
    }
    signals.abort();
    let end = world.netui.measure_at_rest().await;
    println!("after {rounds} full rounds: {end:?}");

    world.netui.tell("type q");
    world.netui.answer(&["quit"]).await;

    // All of them are told, not only the first.
    let growth = end.live_bytes - base.live_bytes;
    let problems: Vec<_> = [
        (end.files > base.files, "open files are left"),
        (end.threads > base.threads, "threads are left"),
        (growth > HEAP_GROWTH, "the heap has grown"),
        (end.rss_kb > RSS_FACTOR * base.rss_kb, "the RSS has grown"),
        (
            allocations > IDLE_ALLOCATIONS_PER_SECOND,
            "too many allocations when idle",
        ),
        (cpu > IDLE_CPU, "too much CPU when idle"),
    ]
    .into_iter()
    .filter_map(|(is_wrong, problem)| is_wrong.then_some(problem))
    .collect();
    assert!(problems.is_empty(), "{problems:?}, {growth} bytes more");
}
