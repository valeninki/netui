use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::{
    app::{ActivePane, App, ConfigField, InputMode},
    event::Effect,
};

/// How far PageUp and PageDown scroll the log.
const LOG_PAGE_ROWS: isize = 10;

/// Returns what has to be done now, if anything.
#[must_use]
pub fn handle_terminal_event(app: &mut App, event: Event) -> Option<Effect> {
    let Event::Key(key) = event else {
        return None;
    };
    if key.kind != KeyEventKind::Press {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
    {
        // The second one does not wait any longer.
        let at_once = app.is_quitting();
        return Some(Effect::Quit { at_once });
    }

    match app.input_mode() {
        InputMode::Input { .. } => match key.code {
            KeyCode::Esc => return app.cancel_password_input(),
            KeyCode::Enter => return app.submit_password(),
            KeyCode::Backspace => app.delete_input_character(),
            KeyCode::Char(character) => app.push_input_character(character),
            _ => {}
        },
        // Not Enter: it opens this dialog, so holding it down would also confirm it.
        InputMode::Confirm { .. } => match key.code {
            KeyCode::Char('n' | 'N') | KeyCode::Esc => app.cancel_confirmation(),
            KeyCode::Char('y' | 'Y') if app.is_busy() => app.show_wait_message(),
            KeyCode::Char('y' | 'Y') => return app.submit_confirmation(),
            _ => {}
        },
        // Always possible, because the action that asks is what makes netui busy.
        InputMode::Keep { .. } => match key.code {
            KeyCode::Char('n' | 'N') | KeyCode::Esc => app.answer_keep_question(false),
            KeyCode::Char('y' | 'Y') => app.answer_keep_question(true),
            _ => {}
        },
        InputMode::Edit { .. } => return handle_config_edit_event(app, key.code),
        InputMode::Log { .. } => return handle_log_event(app, key.code),
        InputMode::Normal => return handle_normal_event(app, key.code),
    }
    None
}

fn handle_normal_event(app: &mut App, key: KeyCode) -> Option<Effect> {
    match key {
        KeyCode::Esc if app.is_busy() => return app.cancel_action(),
        KeyCode::Char('q') | KeyCode::Esc => return Some(Effect::Quit { at_once: false }),
        KeyCode::Tab => app.toggle_active_pane(),
        KeyCode::Down | KeyCode::Char('j') => app.next_selection(),
        KeyCode::Up | KeyCode::Char('k') => app.previous_selection(),
        KeyCode::Enter | KeyCode::Char('e' | 'E' | 'd' | 'D') if app.is_busy() => {
            app.show_wait_message();
        }
        KeyCode::Enter => match app.active_pane() {
            ActivePane::Wifi => return app.toggle_selected_network(),
            ActivePane::Interfaces => app.show_wired_link_control_unavailable(),
        },
        KeyCode::Char('e' | 'E') => {
            app.begin_config_edit();
        }
        KeyCode::Char('d' | 'D') => app.forget_selected_network(),
        KeyCode::Char('l' | 'L') => app.open_log(),
        KeyCode::Char('6') => app.toggle_show_ipv6(),
        _ => {}
    }
    None
}

fn handle_log_event(app: &mut App, key: KeyCode) -> Option<Effect> {
    match key {
        KeyCode::Esc | KeyCode::Char('l' | 'L') => app.close_log(),
        KeyCode::Char('q') => return Some(Effect::Quit { at_once: false }),
        KeyCode::Up | KeyCode::Char('k') => app.scroll_log(1),
        KeyCode::Down | KeyCode::Char('j') => app.scroll_log(-1),
        KeyCode::PageUp => app.scroll_log(LOG_PAGE_ROWS),
        KeyCode::PageDown => app.scroll_log(-LOG_PAGE_ROWS),
        _ => {}
    }
    None
}

fn handle_config_edit_event(app: &mut App, key: KeyCode) -> Option<Effect> {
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
        KeyCode::Enter => return app.submit_config(),
        KeyCode::Backspace => app.delete_input_character(),
        KeyCode::Char(character) => app.push_input_character(character),
        _ => {}
    }
    None
}
