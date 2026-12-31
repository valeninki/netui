use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::{
    app::{ActivePane, App, ConfigField, InputMode, SelectedNetworkAction},
    apply::start_applying,
    connect::{start_connection, start_disconnection, start_forgetting},
};

/// How far PageUp and PageDown scroll the log.
const LOG_PAGE_ROWS: isize = 10;

pub fn handle_terminal_event(app: &mut App, event: Event) {
    if let Event::Key(key) = event
        && key.kind == KeyEventKind::Press
    {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'))
        {
            if app.is_quitting() {
                app.quit_at_once();
            } else {
                app.quit();
            }
            return;
        }

        if matches!(app.input_mode(), InputMode::Input { .. }) {
            match key.code {
                KeyCode::Esc => app.cancel_password_input(),
                // Always possible, because the action that asks is what makes netui busy.
                KeyCode::Enter if app.action_asks_for_password() => app.answer_password_question(),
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
        } else if matches!(app.input_mode(), InputMode::Keep { .. }) {
            // Always possible, because the action that asks is what makes netui busy.
            match key.code {
                KeyCode::Char('n' | 'N') | KeyCode::Esc => app.answer_keep_question(false),
                KeyCode::Char('y' | 'Y') => app.answer_keep_question(true),
                _ => {}
            }
        } else if app.is_editing_config() {
            handle_config_edit_event(app, key.code);
        } else if matches!(app.input_mode(), InputMode::Log { .. }) {
            handle_log_event(app, key.code);
        } else {
            match key.code {
                KeyCode::Esc if app.is_busy() => app.cancel_action(),
                KeyCode::Char('q') | KeyCode::Esc => app.quit(),
                KeyCode::Tab => app.toggle_active_pane(),
                KeyCode::Down | KeyCode::Char('j') => app.next_selection(),
                KeyCode::Up | KeyCode::Char('k') => app.previous_selection(),
                KeyCode::Enter if app.is_busy() => app.show_wait_message(),
                KeyCode::Enter => toggle_selected_item(app),
                KeyCode::Char('e' | 'E') if app.is_busy() => app.show_wait_message(),
                KeyCode::Char('e' | 'E') => {
                    app.begin_config_edit();
                }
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
            if app.submit_config() {
                start_applying(app);
            }
        }
        KeyCode::Backspace => app.delete_input_character(),
        KeyCode::Char(character) => app.push_input_character(character),
        _ => {}
    }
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

    start_connection(app, network, Some(password));
}
