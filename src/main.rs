mod app;
mod backend;
#[cfg(test)]
mod behavior_tests;
mod terminal;
mod text;

use std::{error::Error, future::Future, io, net::IpAddr, time::Duration};

use app::{ActivePane, App, ConfigField, ConfirmAction, InputMode, SelectedNetworkAction, Source};
use backend::{
    BackendError, DnsOverTlsMode, OperationalState, WifiNetwork, WifiSecurity,
    bus::Bus,
    detect_wifi_backend, disconnect_network, forget_network, initiate_connection,
    networkd::NetworkdDbus,
    resolved::{ChangedAdapters, find_bypass, set_dns_over_tls},
};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame, Terminal,
    backend::Backend,
    layout::{Alignment, Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use text::sanitize;
use tokio::{sync::mpsc, time::MissedTickBehavior};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// How long to wait before trying again to reach the system bus.
const START_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct KeyHint {
    key: &'static str,
    label: &'static str,
    drop_priority: u8,
}

const PASSWORD_KEY_HINTS: &[KeyHint] = &[
    KeyHint {
        key: "↵",
        label: "Connect",
        drop_priority: 0,
    },
    KeyHint {
        key: "Esc",
        label: "Cancel",
        drop_priority: 0,
    },
];

const CONFIRM_KEY_HINTS: &[KeyHint] = &[
    KeyHint {
        key: "y",
        label: "Yes",
        drop_priority: 0,
    },
    KeyHint {
        key: "n/Esc",
        label: "No",
        drop_priority: 0,
    },
];

const CONFIG_KEY_HINTS: &[KeyHint] = &[
    KeyHint {
        key: "↑↓/Tab",
        label: "Field",
        drop_priority: 1,
    },
    KeyHint {
        key: "←→/Space",
        label: "Toggle",
        drop_priority: 2,
    },
    KeyHint {
        key: "↵",
        label: "Save",
        drop_priority: 0,
    },
    KeyHint {
        key: "Esc",
        label: "Cancel",
        drop_priority: 0,
    },
];

const NORMAL_KEY_HINTS: &[KeyHint] = &[
    KeyHint {
        key: "q",
        label: "Quit",
        drop_priority: 0,
    },
    KeyHint {
        key: "Tab",
        label: "Pane",
        drop_priority: 0,
    },
    KeyHint {
        key: "↑↓/jk",
        label: "Nav",
        drop_priority: 1,
    },
    KeyHint {
        key: "↵",
        label: "Action",
        drop_priority: 3,
    },
    KeyHint {
        key: "e",
        label: "Edit",
        drop_priority: 2,
    },
    KeyHint {
        key: "d",
        label: "Forget",
        drop_priority: 4,
    },
    KeyHint {
        key: "l",
        label: "Log",
        drop_priority: 1,
    },
    KeyHint {
        key: "6",
        label: "IPv6",
        drop_priority: 0,
    },
];

/// Without the keys that have to wait for the action to end.
const ACTION_KEY_HINTS: &[KeyHint] = &[
    KeyHint {
        key: "Esc",
        label: "Cancel",
        drop_priority: 0,
    },
    KeyHint {
        key: "q",
        label: "Quit",
        drop_priority: 0,
    },
    KeyHint {
        key: "Tab",
        label: "Pane",
        drop_priority: 2,
    },
    KeyHint {
        key: "↑↓/jk",
        label: "Nav",
        drop_priority: 3,
    },
    KeyHint {
        key: "l",
        label: "Log",
        drop_priority: 1,
    },
    KeyHint {
        key: "6",
        label: "IPv6",
        drop_priority: 1,
    },
];

const LOG_KEY_HINTS: &[KeyHint] = &[
    KeyHint {
        key: "↑↓/jk",
        label: "Scroll",
        drop_priority: 1,
    },
    KeyHint {
        key: "PgUp/PgDn",
        label: "Page",
        drop_priority: 2,
    },
    KeyHint {
        key: "Esc/l",
        label: "Close",
        drop_priority: 0,
    },
    KeyHint {
        key: "q",
        label: "Quit",
        drop_priority: 0,
    },
];

/// How far PageUp and PageDown scroll the log.
const LOG_PAGE_ROWS: isize = 10;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    terminal::handle_panics_and_signals()?;
    let (_restore_guard, mut terminal) = terminal::enter()?;
    let app = App::new(Bus::default());
    start_backends(&app);
    let result = run_app(&mut terminal, app, next_terminal_event).await;
    let restore_result = terminal::restore();

    result?;
    restore_result?;
    Ok(())
}

/// Starts the backends without waiting for them. Each has its own task, so that one that
/// hangs does not hold up the other.
fn start_backends(app: &App) {
    let (bus, sender, actions_ended) = (app.bus(), app.backend_event_sender(), app.actions_ended());
    tokio::spawn(async move {
        let detect = || detect_wifi_backend(&bus, bus.timeouts.call);
        match retry(&sender, Source::Wifi, detect).await {
            Some(Some(backend)) => {
                backend.spawn_listener(sender, actions_ended);
            }
            Some(None) => {
                let message = "[Wi-Fi] neither iwd nor wpa_supplicant is running";
                let _ = sender.send(app::BackendEvent::Log(message.into())).await;
            }
            None => {}
        }
    });

    let (bus, sender) = (app.bus(), app.backend_event_sender());
    tokio::spawn(async move {
        let connect = || bus.connect(bus.timeouts.call);
        if let Some(connection) = retry(&sender, Source::Networkd, connect).await {
            NetworkdDbus::from_connection(connection).spawn_listener(sender);
        }
    });
}

/// Tries until it works, or returns `None` once netui is quitting. A failure is reported
/// for `source`, and so is the success that follows one.
async fn retry<T, F>(
    sender: &mpsc::Sender<app::BackendEvent>,
    source: Source,
    attempt: impl Fn() -> F,
) -> Option<T>
where
    F: Future<Output = Result<T, backend::BackendError>>,
{
    let mut failed = false;
    loop {
        match attempt().await {
            Ok(value) => {
                if failed {
                    let event = app::BackendEvent::Recovered(source);
                    sender.send(event).await.ok()?;
                }
                return Some(value);
            }
            Err(error) => {
                failed = true;
                let error = error.to_string();
                let event = app::BackendEvent::Failed { source, error };
                sender.send(event).await.ok()?;
            }
        }
        tokio::time::sleep(START_RETRY_DELAY).await;
    }
}

/// The next event that is already there, without waiting for one.
fn next_terminal_event() -> io::Result<Option<Event>> {
    if event::poll(Duration::ZERO)? {
        event::read().map(Some)
    } else {
        Ok(None)
    }
}

async fn run_app<B: Backend>(
    terminal: &mut Terminal<B>,
    mut app: App,
    mut next_event: impl FnMut() -> io::Result<Option<Event>>,
) -> io::Result<()> {
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    while !app.should_quit() {
        tokio::select! {
            Some(event) = app.recv_backend_event() => app.apply_backend_event(event),
            _ = tick.tick() => {
                while let Some(event) = next_event()? {
                    handle_terminal_event(&mut app, event);
                }
                terminal.draw(|frame| render(frame, &mut app))?;
            }
        }
    }

    Ok(())
}

fn handle_terminal_event(app: &mut App, event: Event) {
    if let Event::Key(key) = event
        && key.kind == KeyEventKind::Press
    {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'))
        {
            app.quit();
            return;
        }

        if matches!(app.input_mode(), InputMode::Input { .. }) {
            match key.code {
                KeyCode::Esc => app.cancel_password_input(),
                KeyCode::Enter if app.is_busy() => app.show_wait_message(),
                KeyCode::Enter => submit_connection(app),
                KeyCode::Backspace => app.delete_input_character(),
                KeyCode::Char(character) => app.push_input_character(character),
                _ => {}
            }
        } else if matches!(app.input_mode(), InputMode::Confirm { .. }) {
            // Not Enter: it opens this dialog, so holding it down would also confirm it.
            match key.code {
                KeyCode::Char('n' | 'N') | KeyCode::Esc => app.cancel_confirmation(),
                KeyCode::Char('y' | 'Y') if app.is_busy() => app.show_wait_message(),
                KeyCode::Char('y' | 'Y') => {
                    let action = app.submit_confirmation();
                    start_network_action(app, action);
                }
                _ => {}
            }
        } else if app.is_editing_config() {
            handle_config_edit_event(app, key.code);
        } else if matches!(app.input_mode(), InputMode::Log { .. }) {
            handle_log_event(app, key.code);
        } else {
            match key.code {
                KeyCode::Esc if app.action_is_running() => app.cancel_action(),
                KeyCode::Char('q') | KeyCode::Esc => app.quit(),
                KeyCode::Tab => app.toggle_active_pane(),
                KeyCode::Down | KeyCode::Char('j') => app.next_selection(),
                KeyCode::Up | KeyCode::Char('k') => app.previous_selection(),
                KeyCode::Enter if app.is_busy() => app.show_wait_message(),
                KeyCode::Enter => toggle_selected_item(app),
                KeyCode::Char('e' | 'E') if app.is_busy() => app.show_wait_message(),
                KeyCode::Char('e' | 'E') => begin_config_edit(app),
                KeyCode::Char('d' | 'D') if app.is_busy() => app.show_wait_message(),
                KeyCode::Char('d' | 'D') => app.forget_selected_network(),
                KeyCode::Char('l' | 'L') => app.open_log(),
                KeyCode::Char('6') => app.toggle_show_ipv6(),
                _ => {}
            }
        }
    }
}

fn handle_log_event(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Esc | KeyCode::Char('l' | 'L') => app.close_log(),
        KeyCode::Char('q') => app.quit(),
        KeyCode::Up | KeyCode::Char('k') => app.scroll_log(1),
        KeyCode::Down | KeyCode::Char('j') => app.scroll_log(-1),
        KeyCode::PageUp => app.scroll_log(LOG_PAGE_ROWS),
        KeyCode::PageDown => app.scroll_log(-LOG_PAGE_ROWS),
        _ => {}
    }
}

fn handle_config_edit_event(app: &mut App, key: KeyCode) {
    match key {
        KeyCode::Esc => app.cancel_config_edit(),
        KeyCode::Tab | KeyCode::Down => app.next_config_field(),
        KeyCode::BackTab | KeyCode::Up => app.previous_config_field(),
        KeyCode::Left => match app.edit_field() {
            Some(ConfigField::Method) => app.toggle_edit_method(),
            Some(ConfigField::DnsOverTls) => app.cycle_edit_dot_mode(true),
            _ => {}
        },
        KeyCode::Right | KeyCode::Char(' ') => match app.edit_field() {
            Some(ConfigField::Method) => app.toggle_edit_method(),
            Some(ConfigField::DnsOverTls) => app.cycle_edit_dot_mode(false),
            _ => {}
        },
        KeyCode::Enter if app.is_busy() => app.show_wait_message(),
        KeyCode::Enter => {
            app.submit_config();
        }
        KeyCode::Backspace => app.delete_input_character(),
        KeyCode::Char(character) => app.push_input_character(character),
        _ => {}
    }
}

fn begin_config_edit(app: &mut App) {
    app.begin_config_edit();
}

fn toggle_selected_item(app: &mut App) {
    match app.active_pane() {
        ActivePane::Wifi => {
            let action = app.toggle_selected_network();
            start_network_action(app, action);
        }
        ActivePane::Interfaces => app.show_wired_link_control_unavailable(),
    }
}

fn start_network_action(app: &mut App, action: Option<SelectedNetworkAction>) {
    match action {
        Some(SelectedNetworkAction::Connect { network, password }) => {
            start_connection(app, network, password);
        }
        Some(SelectedNetworkAction::Disconnect { network }) => start_disconnection(app, network),
        Some(SelectedNetworkAction::Forget { network }) => start_forgetting(app, network),
        None => {}
    }
}

fn submit_connection(app: &mut App) {
    let Some((network, password)) = app.submit_password() else {
        return;
    };

    start_connection(app, network, password);
}

fn start_connection(app: &mut App, network: WifiNetwork, password: String) {
    let Some(mut cancel) = app.begin_backend_action() else {
        return;
    };
    let (bus, sender) = (app.bus(), app.backend_event_sender());
    let changed = app.changed_adapters();
    let config = app.wifi_config(&network);
    let chosen = config.dns_over_tls;
    let has_dns_servers = config
        .dns_server_list()
        .is_ok_and(|servers| !servers.is_empty());
    let adapter = network.objects.adapter.clone();

    let task = tokio::spawn(async move {
        let result = initiate_connection(&bus, &network, password, &mut cancel).await;
        let connected = result.is_ok();
        let outcome = format!("Connected to {}", network.ssid);
        let mode = changed.mode_to_set(&network.objects.adapter, chosen);
        let result = match result {
            Ok(()) if mode.is_some() => Ok(dns_pending_message(&outcome)),
            Ok(()) => Ok(outcome.clone()),
            Err(BackendError::Canceled) => Ok(format!("Connection to {} canceled", network.ssid)),
            Err(error) => Err(error.to_string()),
        };
        let _ = sender
            .send(app::BackendEvent::ActionCompleted(result))
            .await;
        if !connected {
            return;
        }
        if let Some(mode) = mode
            && !set_dns_policy(&bus, &changed, &sender, &network, mode, &outcome).await
        {
            return;
        }
        let what = match (mode, has_dns_servers) {
            // Checked while it is set, or it is not said to be set.
            (Some(DnsOverTlsMode::Strict), _) => return,
            (Some(DnsOverTlsMode::Off), false) => "DoT mode",
            (Some(DnsOverTlsMode::Off), true) => "DNS servers and DoT mode",
            (_, true) => "DNS servers",
            (_, false) => return,
        };
        let warning = match find_bypass(&bus, &network).await {
            Ok((interface, Some(reason))) => app::BackendEvent::DnsWarning(format!(
                "No effect: {what} of {interface}. {reason}. {outcome}"
            )),
            Ok((_, None)) => return,
            Err(error) => {
                app::BackendEvent::Log(format!("[DNS] Could not check where lookups go: {error}"))
            }
        };
        let _ = sender.send(warning).await;
    });
    app.replace_adapter_task(adapter, task.abort_handle());
}

fn start_disconnection(app: &mut App, network: WifiNetwork) {
    let Some(mut cancel) = app.begin_backend_action() else {
        return;
    };
    let (bus, sender) = (app.bus(), app.backend_event_sender());
    let changed = app.changed_adapters();
    let adapter = network.objects.adapter.clone();

    let task = tokio::spawn(async move {
        let result = disconnect_network(&bus, &network, &mut cancel).await;
        let disconnected = result.is_ok();
        let outcome = format!("Disconnected from {}", network.ssid);
        // iwd may join another network by itself, and that one should not go without DoT
        // only because eduroam has to.
        let mode = if network.ssid.eq_ignore_ascii_case("eduroam") {
            changed.mode_to_set(&network.objects.adapter, DnsOverTlsMode::Default)
        } else {
            None
        };
        let result = match result {
            Ok(()) if mode.is_some() => Ok(dns_pending_message(&outcome)),
            Ok(()) => Ok(outcome.clone()),
            Err(BackendError::Canceled) => Ok(format!(
                "Stopped waiting, {} may still disconnect",
                network.ssid
            )),
            Err(error) => Err(error.to_string()),
        };
        let _ = sender
            .send(app::BackendEvent::ActionCompleted(result))
            .await;
        if disconnected && let Some(mode) = mode {
            set_dns_policy(&bus, &changed, &sender, &network, mode, &outcome).await;
        }
    });
    app.replace_adapter_task(adapter, task.abort_handle());
}

/// The status while the mode is being set. It begins with what is missing, because narrow
/// footers cut off the rest, and "Connected" alone would hide it.
fn dns_pending_message(outcome: &str) -> String {
    format!("DoT pending. {outcome}")
}

/// Sets `mode` on the adapter of `network`, after an action that ended with `outcome`.
/// Returns whether that worked.
async fn set_dns_policy(
    bus: &Bus,
    changed: &ChangedAdapters,
    sender: &mpsc::Sender<app::BackendEvent>,
    network: &WifiNetwork,
    mode: DnsOverTlsMode,
    outcome: &str,
) -> bool {
    let change = match mode {
        DnsOverTlsMode::Default => "reset to default",
        DnsOverTlsMode::Off => "turned off",
        DnsOverTlsMode::Strict => "set to strict",
    };
    let result = match set_dns_over_tls(bus, changed, network, mode).await {
        Ok(interface) => Ok(format!("{outcome}, DoT {change} on {interface}")),
        Err(error) if error.is_unconfirmed() => {
            Err(format!("DoT not confirmed: {error}. {outcome}"))
        }
        Err(error) => Err(format!("DoT not {change}: {error}. {outcome}")),
    };
    let pending = dns_pending_message(outcome);
    let is_set = result.is_ok();
    let _ = sender
        .send(app::BackendEvent::DnsOverTlsSet { pending, result })
        .await;
    is_set
}

fn start_forgetting(app: &mut App, network: WifiNetwork) {
    let Some(mut cancel) = app.begin_backend_action() else {
        return;
    };
    let (bus, sender) = (app.bus(), app.backend_event_sender());

    tokio::spawn(async move {
        let result = match forget_network(&bus, &network, &mut cancel).await {
            Ok(()) => Ok(format!("Network {} forgotten", network.ssid)),
            Err(BackendError::Canceled) => Ok(format!(
                "Stopped waiting, {} may still be forgotten",
                network.ssid
            )),
            Err(error) => Err(error.to_string()),
        };
        let _ = sender
            .send(app::BackendEvent::ActionCompleted(result))
            .await;
    });
}

fn render(frame: &mut Frame, app: &mut App) {
    let [content_area, footer_area] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(3)]).areas(frame.area());
    let [wifi_area, interface_area] =
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
            .areas(content_area);

    render_wifi_networks(frame, app, wifi_area);
    render_interfaces(frame, app, interface_area);

    render_footer(frame, app, footer_area);

    match app.input_mode() {
        InputMode::Input { .. } => render_password_input(frame, app, content_area),
        InputMode::Confirm { action, network } => {
            render_confirmation(frame, *action, network, content_area);
        }
        InputMode::Edit { .. } => render_config_input(frame, app, content_area),
        InputMode::Log { .. } => render_log(frame, app, content_area),
        InputMode::Normal => {}
    }
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let footer = Block::default()
        .title(Span::styled(" Status ", Style::default().fg(Color::Cyan)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));
    let footer_area = footer.inner(area);
    frame.render_widget(footer, area);

    let status_area = footer_area;
    let bindings = if matches!(app.input_mode(), InputMode::Input { .. }) {
        PASSWORD_KEY_HINTS
    } else if matches!(app.input_mode(), InputMode::Confirm { .. }) {
        CONFIRM_KEY_HINTS
    } else if app.is_editing_config() {
        CONFIG_KEY_HINTS
    } else if matches!(app.input_mode(), InputMode::Log { .. }) {
        LOG_KEY_HINTS
    } else if app.action_is_running() {
        ACTION_KEY_HINTS
    } else {
        NORMAL_KEY_HINTS
    };
    let (key_hints, key_hint_width) = key_hint_line(bindings, status_area.width.saturating_sub(18));
    let [message_area, key_hints_area] = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(key_hint_width.min(status_area.width.saturating_sub(1))),
    ])
    .areas(status_area);

    let status_color = if app.wifi_scanning() {
        Color::Cyan
    } else if app.status_is_error() {
        Color::Red
    } else {
        Color::Green
    };
    let status_message = if app.wifi_scanning() {
        "Scanning..."
    } else {
        app.status_message()
    };
    frame.render_widget(
        Paragraph::new(Line::from(truncate_line(
            status_message,
            message_area.width,
        )))
        .style(Style::default().fg(status_color)),
        message_area,
    );
    frame.render_widget(
        Paragraph::new(key_hints).alignment(Alignment::Right),
        key_hints_area,
    );
}

/// Sanitizes `value` and cuts it to `width` terminal columns.
fn truncate_line(value: &str, width: u16) -> String {
    let mut output = String::new();
    let mut used_width: usize = 0;

    for character in sanitize(value).chars() {
        let character_width = character.width().unwrap_or(0);
        if used_width.saturating_add(character_width) > usize::from(width) {
            break;
        }
        output.push(character);
        used_width += character_width;
    }

    output
}

fn key_hint_line(bindings: &[KeyHint], max_width: u16) -> (Line<'static>, u16) {
    let mut visible = bindings.to_vec();
    while key_hint_width(&visible) > usize::from(max_width) {
        let Some(index) = visible
            .iter()
            .enumerate()
            .filter(|(_, hint)| hint.drop_priority > 0)
            .max_by_key(|(_, hint)| hint.drop_priority)
            .map(|(index, _)| index)
        else {
            return (Line::default(), 0);
        };
        visible.remove(index);
    }

    let mut spans = Vec::new();
    for (index, hint) in visible.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(
            format!("[{}]", hint.key),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {}", hint.label),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM),
        ));
    }

    (Line::from(spans), key_hint_width(&visible) as u16)
}

fn key_hint_width(bindings: &[KeyHint]) -> usize {
    bindings
        .iter()
        .enumerate()
        .map(|(index, hint)| {
            usize::from(index > 0) * 2
                + UnicodeWidthStr::width(hint.key)
                + 2
                + 1
                + UnicodeWidthStr::width(hint.label)
        })
        .sum()
}

fn render_password_input(frame: &mut Frame, app: &App, content_area: Rect) {
    let InputMode::Input { network } = app.input_mode() else {
        return;
    };

    let modal_area = modal_area(content_area, 60, 4);
    let masked_password = "*".repeat(app.input_buffer().chars().count());
    let input_line = format!("Password: {masked_password}");
    let modal = Paragraph::new(vec![
        Line::from(input_line.clone()),
        Line::styled(
            "Enter to connect, Esc to cancel",
            Style::default().fg(Color::DarkGray),
        ),
    ])
    .block(
        Block::default()
            .title(Span::styled(
                format!(" Password for {} ", sanitize(&network.ssid)),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );

    frame.render_widget(Clear, modal_area);
    frame.render_widget(modal, modal_area);

    let cursor_x = modal_area
        .x
        .saturating_add(1)
        .saturating_add(input_line.len() as u16)
        .min(
            modal_area
                .x
                .saturating_add(modal_area.width.saturating_sub(2)),
        );
    frame.set_cursor_position(Position::new(cursor_x, modal_area.y.saturating_add(1)));
}

/// Names the network in full, unlike the list, which cuts long names off.
fn render_confirmation(
    frame: &mut Frame,
    action: ConfirmAction,
    network: &WifiNetwork,
    content_area: Rect,
) {
    let name = sanitize(&network.ssid);
    let label = |text| Span::styled(text, Style::default().fg(Color::DarkGray));
    let mut lines = vec![
        // In quotes, because a name can start or end with a space.
        Line::from(vec![
            label("Network  : "),
            Span::styled(
                format!("\"{name}\""),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            label("Security : "),
            Span::raw(wifi_security_label(network.security)),
        ]),
    ];
    if name.as_bytes() != network.ssid_bytes {
        // Other names can look the same once they are made safe to draw.
        let bytes: String = network
            .ssid_bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        lines.push(Line::from(vec![label("Hex name : "), Span::raw(bytes)]));
    }
    if action == ConfirmAction::Forget {
        lines.push(Line::raw(
            "The saved profile and its passphrase are deleted.",
        ));
    }
    if network.connected {
        lines.push(Line::raw(
            "You are connected to it now and will go offline.",
        ));
    }
    lines.push(Line::styled(
        "y to confirm, n or Esc to cancel",
        Style::default().fg(Color::DarkGray),
    ));

    let modal_area = modal_area(content_area, 78, lines.len() as u16 + 2);
    let modal = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(Span::styled(
                match action {
                    ConfirmAction::Disconnect => " Disconnect from this network? ",
                    ConfirmAction::Forget => " Forget this network? ",
                },
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow)),
    );
    frame.render_widget(Clear, modal_area);
    frame.render_widget(modal, modal_area);
}

/// The log in place of both panes, newest last. Long entries are wrapped, not cut off.
fn render_log(frame: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::default()
        .title(Span::styled(
            " Log, newest last ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    let mut rows: Vec<String> = app
        .logs()
        .flat_map(|entry| wrap_entry(entry, usize::from(inner.width)))
        .collect();
    if rows.is_empty() {
        rows.push("Nothing has been logged yet".into());
    }

    let hidden = rows.len().saturating_sub(usize::from(inner.height));
    let top = hidden - app.clamp_log_scroll(hidden);
    let lines: Vec<Line> = rows
        .into_iter()
        .skip(top)
        .take(usize::from(inner.height))
        .map(Line::from)
        .collect();

    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Splits a log entry, which is already sanitized, into rows of at most `width` columns.
/// It breaks between words where it can, and indents all rows but the first.
fn wrap_entry(entry: &str, width: usize) -> Vec<String> {
    let indent = if width > 4 { "  " } else { "" };
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    let mut has_text = false;

    for word in entry.split_inclusive(' ') {
        let word_width: usize = word.trim_end().chars().filter_map(|c| c.width()).sum();
        if has_text && used + word_width > width && indent.len() + word_width <= width {
            rows.push(std::mem::replace(&mut row, indent.into()));
            used = indent.len();
            has_text = false;
        }
        for character in word.chars() {
            let character_width = character.width().unwrap_or(0);
            if has_text && used + character_width > width {
                rows.push(std::mem::replace(&mut row, indent.into()));
                used = indent.len();
                has_text = false;
                if character == ' ' {
                    continue;
                }
            }
            row.push(character);
            used += character_width;
            has_text = true;
        }
    }
    if has_text || rows.is_empty() {
        rows.push(row);
    }

    rows
}

/// The place of a dialog: centered, near the bottom, and no larger than `area`.
fn modal_area(area: Rect, width: u16, height: u16) -> Rect {
    let width = area.width.min(width);
    let height = area.height.min(height);
    let x = area.x.saturating_add(area.width.saturating_sub(width) / 2);
    let y = area
        .y
        .saturating_add(area.height.saturating_sub(height).saturating_sub(2));

    Rect::new(x, y, width, height)
}

fn render_config_input(frame: &mut Frame, app: &App, content_area: Rect) {
    let Some(target) = app.edit_target() else {
        return;
    };
    let Some(active_field) = app.edit_field() else {
        return;
    };

    let modal_area = modal_area(content_area, 76, 9);
    let config = app.edit_config();
    let fields = [
        (ConfigField::Method, ipv4_method_label(config.ipv4_method)),
        (
            ConfigField::IpAddress,
            if config.ipv4_method == backend::Ipv4Method::Static {
                config.ip_address.as_str()
            } else {
                "DHCP (disabled)"
            },
        ),
        (
            ConfigField::Gateway,
            if config.ipv4_method == backend::Ipv4Method::Static {
                config.gateway.as_str()
            } else {
                "DHCP (disabled)"
            },
        ),
        (ConfigField::Dns, config.dns_servers.as_str()),
        (ConfigField::DnsOverTls, dot_mode_label(config.dns_over_tls)),
    ];
    let lines = fields.into_iter().map(|(field, value)| {
        let marker = if field == active_field { "> " } else { "  " };
        let disabled = config.ipv4_method == backend::Ipv4Method::Dhcp
            && matches!(field, ConfigField::IpAddress | ConfigField::Gateway);
        Line::from(vec![
            Span::styled(
                marker,
                Style::default().fg(if field == active_field {
                    Color::Cyan
                } else if disabled {
                    Color::DarkGray
                } else {
                    Color::DarkGray
                }),
            ),
            Span::styled(
                format!("{:<16}: ", field.label()),
                Style::default().fg(if disabled {
                    Color::DarkGray
                } else if field == active_field {
                    Color::Cyan
                } else {
                    Color::Reset
                }),
            ),
            Span::styled(
                // Typed or pasted. One character stays one, so the cursor still fits.
                sanitize(value),
                Style::default().fg(if disabled {
                    Color::DarkGray
                } else {
                    Color::Reset
                }),
            ),
        ])
    });
    let modal = Paragraph::new(
        lines
            .chain(std::iter::once(Line::styled(
                "Tab/Up/Down navigate, Left/Right/Space toggle, Enter saves, Esc cancels",
                Style::default().fg(Color::DarkGray),
            )))
            .collect::<Vec<_>>(),
    )
    .block(
        Block::default()
            .title(Span::styled(
                format!(" Connection Profile: {} ", sanitize(target.display_name())),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );

    frame.render_widget(Clear, modal_area);
    frame.render_widget(modal, modal_area);

    let (row, value) = match active_field {
        ConfigField::Method => (0, ipv4_method_label(config.ipv4_method)),
        ConfigField::IpAddress => (1, config.ip_address.as_str()),
        ConfigField::Gateway => (2, config.gateway.as_str()),
        ConfigField::Dns => (3, config.dns_servers.as_str()),
        ConfigField::DnsOverTls => (4, dot_mode_label(config.dns_over_tls)),
    };
    let field_prefix_width = 2 + 16 + 2;
    let cursor_x = modal_area
        .x
        .saturating_add(1)
        .saturating_add(field_prefix_width)
        .saturating_add(value.chars().count() as u16)
        .min(
            modal_area
                .x
                .saturating_add(modal_area.width.saturating_sub(2)),
        );
    frame.set_cursor_position(Position::new(
        cursor_x,
        modal_area.y.saturating_add(1).saturating_add(row),
    ));
}

fn ipv4_method_label(method: backend::Ipv4Method) -> &'static str {
    match method {
        backend::Ipv4Method::Dhcp => "DHCP",
        backend::Ipv4Method::Static => "Static",
    }
}

fn dot_mode_label(mode: DnsOverTlsMode) -> &'static str {
    match mode {
        DnsOverTlsMode::Default => "Default",
        DnsOverTlsMode::Off => "Off",
        DnsOverTlsMode::Strict => "Strict",
    }
}

fn render_wifi_networks(frame: &mut Frame, app: &mut App, area: ratatui::layout::Rect) {
    let is_active = app.is_active_pane(ActivePane::Wifi);
    let mut items = app
        .interfaces()
        .iter()
        .filter(|interface| interface.is_wired)
        .map(|interface| {
            let carrier = if interface.carrier {
                ("Carrier: On", Color::Green)
            } else {
                ("Carrier: Off", Color::Red)
            };
            let mut spans = vec![
                Span::styled(format!("{:<8}", "[ETH]"), Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!("{:<20}", truncate_column(&interface.name, 20)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("{:<14}", carrier.0), Style::default().fg(carrier.1)),
            ];
            spans.extend(interface_address_spans(
                &interface.ip_addresses,
                app.show_ipv6(),
            ));
            ListItem::new(Line::from(spans))
        })
        .collect::<Vec<_>>();
    items.extend(app.wifi_networks().iter().map(|network| {
        let signal_color = match network.signal_strength {
            70..=100 => Color::Green,
            40..=69 => Color::Yellow,
            _ => Color::Red,
        };
        let connected = network
            .connected
            .then(|| Span::styled(" connected", Style::default().fg(Color::Green)));
        let mut spans = vec![
            Span::styled(
                format!("{:<8}", "[Wi-Fi]"),
                Style::default().fg(Color::Yellow),
            ),
            Span::styled(
                format!("{:<20}", truncate_column(&network.ssid, 20)),
                Style::default().fg(if network.connected {
                    Color::Green
                } else {
                    Color::Reset
                }),
            ),
            Span::styled(
                format!("{:>4}%", network.signal_strength),
                Style::default().fg(signal_color),
            ),
            Span::styled(
                format!(" {:<9}", wifi_security_label(network.security)),
                Style::default().fg(Color::Cyan),
            ),
        ];
        if let Some(connected) = connected {
            spans.push(connected);
        }
        ListItem::new(Line::from(spans))
    }));
    if items.is_empty() {
        items.push(
            ListItem::new("No Ethernet or Wi-Fi connections found")
                .style(Style::default().fg(Color::DarkGray)),
        );
    }
    let list = List::new(items)
        .block(
            Block::default()
                .title(Span::styled(
                    " Network Connections ",
                    Style::default().fg(Color::Cyan),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if is_active {
                    Color::White
                } else {
                    Color::DarkGray
                })),
        )
        .highlight_symbol(if is_active { "> " } else { "" })
        .highlight_style(if is_active {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        });

    frame.render_stateful_widget(list, area, app.wifi_list_state());
}

fn render_interfaces(frame: &mut Frame, app: &mut App, area: ratatui::layout::Rect) {
    let is_active = app.is_active_pane(ActivePane::Interfaces);
    let items = if app.interfaces().is_empty() {
        vec![
            ListItem::new("No interfaces reported by systemd-networkd")
                .style(Style::default().fg(Color::DarkGray)),
        ]
    } else {
        app.interfaces()
            .iter()
            .map(|interface| {
                let loopback = interface.is_loopback || interface.name == "lo";
                let state_label = if loopback
                    && matches!(interface.operational_state, OperationalState::Unknown)
                {
                    "loopback"
                } else {
                    operational_state_label(interface.operational_state)
                };
                let state_color = if loopback && state_label == "loopback" {
                    Color::Cyan
                } else {
                    match interface.operational_state {
                        OperationalState::Routable => Color::Green,
                        OperationalState::Degraded
                        | OperationalState::Off
                        | OperationalState::NoCarrier => Color::Red,
                        OperationalState::Dormant => Color::Yellow,
                        OperationalState::Unknown => Color::Cyan,
                    }
                };
                let carrier_on = interface.carrier || loopback;
                let is_active =
                    carrier_on || matches!(interface.operational_state, OperationalState::Routable);
                let interface_style = if is_active {
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let interface_kind = if loopback {
                    ("[LOOP]", Color::Cyan)
                } else if interface.is_wired {
                    ("[ETH]", Color::Cyan)
                } else if interface.is_wireless {
                    ("[Wi-Fi]", Color::Yellow)
                } else if is_vpn_interface(&interface.name) {
                    ("[VPN]", Color::Magenta)
                } else {
                    ("[Other]", Color::DarkGray)
                };
                let carrier = if carrier_on {
                    ("Carrier: On", Color::Green)
                } else {
                    ("Carrier: Off", Color::Red)
                };
                let mut spans = vec![
                    Span::styled(
                        format!("{:<9}", interface_kind.0),
                        Style::default().fg(interface_kind.1),
                    ),
                    Span::styled(
                        format!("{:<12}", truncate_column(&interface.name, 12)),
                        interface_style,
                    ),
                    Span::styled(
                        format!("{:<12}", truncate_column(state_label, 12)),
                        interface_style.fg(state_color),
                    ),
                    Span::styled(format!("{:<14}", carrier.0), interface_style.fg(carrier.1)),
                ];
                spans.extend(interface_address_spans(
                    &interface.ip_addresses,
                    app.show_ipv6(),
                ));
                ListItem::new(Line::from(spans))
            })
            .collect()
    };
    let interfaces = List::new(items)
        .block(
            Block::default()
                .title(Span::styled(
                    " Network Interfaces ",
                    Style::default().fg(Color::Cyan),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if is_active {
                    Color::White
                } else {
                    Color::DarkGray
                })),
        )
        .highlight_symbol(if is_active { "> " } else { "" })
        .highlight_style(if is_active {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        });
    frame.render_stateful_widget(interfaces, area, app.interface_list_state());
}

fn interface_address_spans(addresses: &[IpAddr], show_ipv6: bool) -> Vec<Span<'static>> {
    let visible_addresses = addresses
        .iter()
        .filter(|address| should_render_address(address, show_ipv6))
        .collect::<Vec<_>>();

    if visible_addresses.is_empty() {
        return vec![Span::styled(
            " no address",
            Style::default().fg(Color::DarkGray),
        )];
    }

    let mut spans = vec![Span::raw(" ")];
    for (index, address) in visible_addresses.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(", "));
        }
        let style = if address.is_ipv6() {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().fg(Color::Reset)
        };
        spans.push(Span::styled(address.to_string(), style));
    }

    spans
}

fn should_render_address(address: &IpAddr, show_ipv6: bool) -> bool {
    match address {
        IpAddr::V4(_) => true,
        IpAddr::V6(address) => show_ipv6 && !address.is_unicast_link_local(),
    }
}

fn is_vpn_interface(interface_name: &str) -> bool {
    let interface_name = interface_name.to_lowercase();
    ["awg", "wg", "openvpn", "ovpn", "tailscale", "vpn"]
        .iter()
        .any(|keyword| interface_name.contains(keyword))
}

/// Sanitizes `value` and cuts it to `width` characters.
fn truncate_column(value: &str, width: usize) -> String {
    let value = sanitize(value);
    let mut characters = value.chars();
    let truncated: String = characters.by_ref().take(width).collect();
    if characters.next().is_none() || width < 3 {
        return truncated;
    }

    format!(
        "{}...",
        truncated.chars().take(width - 3).collect::<String>()
    )
}

fn wifi_security_label(security: WifiSecurity) -> &'static str {
    match security {
        WifiSecurity::Open => "open",
        WifiSecurity::Wep => "WEP",
        WifiSecurity::WpaPersonal => "WPA-Personal",
        WifiSecurity::WpaEnterprise => "WPA-Enterprise",
        WifiSecurity::Unknown => "unknown",
    }
}

fn operational_state_label(state: OperationalState) -> &'static str {
    match state {
        OperationalState::Unknown => "unknown",
        OperationalState::Off => "off",
        OperationalState::NoCarrier => "no-carrier",
        OperationalState::Dormant => "dormant",
        OperationalState::Degraded => "degraded",
        OperationalState::Routable => "routable",
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::{NORMAL_KEY_HINTS, key_hint_line, should_render_address, truncate_line};

    #[test]
    fn truncates_and_sanitizes_footer_lines() {
        assert_eq!(truncate_line("first\nsecond", 20), "first�second");
        assert_eq!(truncate_line("first\rsecond", 20), "first�second");
        assert_eq!(truncate_line("a long status", 8), "a long s");
        assert_eq!(truncate_line("\x1b[31mred\x1b[0m", 20), "�[31mred�[0m");
        assert_eq!(truncate_line("wide 界界", 7), "wide 界");
        assert_eq!(truncate_line("status", 0), "");
    }

    #[test]
    fn hides_link_local_ipv6_and_respects_ipv6_visibility() {
        assert!(should_render_address(
            &IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
            false
        ));
        assert!(!should_render_address(
            &"fe80::1".parse::<Ipv6Addr>().unwrap().into(),
            true
        ));
        assert!(!should_render_address(
            &"2001:db8::1".parse::<Ipv6Addr>().unwrap().into(),
            false
        ));
        assert!(should_render_address(
            &"2001:db8::1".parse::<Ipv6Addr>().unwrap().into(),
            true
        ));
    }

    #[test]
    fn narrow_key_hints_preserve_core_navigation() {
        let (line, width) = key_hint_line(NORMAL_KEY_HINTS, 30);
        let rendered = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();

        assert_eq!(width, 30);
        assert!(rendered.contains("[q] Quit"));
        assert!(rendered.contains("[Tab] Pane"));
        assert!(rendered.contains("[6] IPv6"));
        assert!(!rendered.contains("Forget"));
        assert!(!rendered.contains("Action"));
    }
}
