//! The settings page: the editable settings of `config.toml` (`config_edit::settings()`),
//! one row each. Enter toggles a bool, cycles a choice, or opens an inline text field for
//! anything else; `x`/`d` resets a setting to its default (removes the key). A save writes
//! the file (keeping comments), reloads it, applies it locally and asks the daemon to
//! reload too. The file write is the only I/O here.

use super::{App, Screen, Sel};
use crate::keymap::{Action, KeySpec};
use crate::protocol::ClientMsg;
use crate::sidebar;
use crate::widgets::TextInput;
use mimir_core::config_edit::{self, SettingDef, SettingKind, SettingValue};
use ratatui::crossterm::event::{KeyCode, KeyEvent};

#[derive(Clone, Debug, Default)]
pub struct SettingsUi {
    /// Index into `config_edit::settings()`.
    pub cursor: usize,
    /// The inline text field of the setting being edited.
    pub editing: Option<TextInput>,
    /// Why the last edit was not saved (shown under the field).
    pub error: Option<String>,
    /// Where back/esc returns to.
    pub prev: Option<Sel>,
}

impl App {
    /// The setting under the cursor.
    pub fn selected_setting(&self) -> Option<&'static SettingDef> {
        config_edit::settings().get(self.settings.cursor)
    }

    pub(super) fn settings_action(&mut self, a: Action) {
        let n = config_edit::settings().len();
        match a {
            Action::SelectNext | Action::SelectPrev => {
                self.settings.cursor = if a == Action::SelectNext {
                    (self.settings.cursor + 1).min(n.saturating_sub(1))
                } else {
                    self.settings.cursor.saturating_sub(1)
                };
                self.settings.editing = None;
                self.settings.error = None;
            }
            Action::SettingsEdit => self.edit_setting(),
            Action::SettingsReset => {
                if let Some(def) = self.selected_setting() {
                    self.save_setting(def, None);
                }
            }
            _ => {}
        }
    }

    fn edit_setting(&mut self) {
        let Some(def) = self.selected_setting() else {
            return;
        };
        let cur = config_edit::get(&self.config, def.key);
        match def.kind {
            SettingKind::Bool => {
                let on = matches!(cur, Some(SettingValue::Bool(true)));
                self.save_setting(def, Some(SettingValue::Bool(!on)));
            }
            SettingKind::Choice(opts) if !opts.is_empty() => {
                let cur = cur.map(|v| config_edit::display(&v)).unwrap_or_default();
                let next = match opts.iter().position(|o| *o == cur) {
                    Some(i) => opts[(i + 1) % opts.len()],
                    None => opts[0],
                };
                self.save_setting(def, Some(SettingValue::Str(next.to_string())));
            }
            _ => {
                let text = cur.map(|v| config_edit::display(&v)).unwrap_or_default();
                self.settings.editing = Some(TextInput::new(&text));
                self.settings.error = None;
            }
        }
    }

    /// Keys while the inline field is open: Enter saves, Esc cancels, the rest edit.
    pub(super) fn settings_edit_key(&mut self, ev: &KeyEvent) -> bool {
        let Some(mut ed) = self.settings.editing.take() else {
            return false;
        };
        match ev.code {
            KeyCode::Esc => self.settings.error = None,
            KeyCode::Enter => {
                let Some(def) = self.selected_setting() else {
                    return true;
                };
                match config_edit::parse_input(def, &ed.value()) {
                    Ok(v) => {
                        if !self.save_setting(def, v) {
                            self.settings.editing = Some(ed);
                        }
                    }
                    Err(e) => {
                        self.error(format!("{}: {e}", def.key));
                        self.settings.error = Some(e);
                        self.settings.editing = Some(ed);
                    }
                }
            }
            _ => {
                ed.handle_key(ev);
                self.settings.editing = Some(ed);
            }
        }
        true
    }

    fn settings_failed(&mut self, def: &SettingDef, msg: String) -> bool {
        self.error(format!("{}: {msg}", def.key));
        self.settings.error = Some(msg);
        false
    }

    /// Write `value` (None: remove the key, back to the default), reload the file and apply
    /// it here and in the daemon. On failure nothing changes and the error is shown.
    fn save_setting(&mut self, def: &SettingDef, value: Option<SettingValue>) -> bool {
        if def.key == "leader"
            && let Some(SettingValue::Str(s)) = &value
            && KeySpec::parse(s).is_none()
        {
            return self.settings_failed(
                def,
                format!("'{s}' is not a key (try ctrl-space or ctrl-a)"),
            );
        }
        let reset = value.is_none();
        if let Err(e) = config_edit::write_setting(&self.config_path, def.key, value) {
            return self.settings_failed(def, format!("{e:#}"));
        }
        let cfg = match config_edit::try_load(&self.config_path) {
            Ok(c) => c,
            Err(e) => return self.settings_failed(def, format!("{e:#}")),
        };
        self.settings.editing = None;
        self.settings.error = None;
        self.notice(if reset {
            format!("reset {} to default", def.key)
        } else {
            format!("saved {}", def.key)
        });
        // After the notice, so keymap/leader warnings replace it.
        self.apply_config(&cfg);
        self.send(ClientMsg::ReloadConfig);
        true
    }

    /// Back from the settings page to where it was opened from.
    pub(super) fn leave_settings(&mut self) {
        self.settings.editing = None;
        self.settings.error = None;
        let rows = self.rows();
        let prev = self
            .settings
            .prev
            .take()
            .filter(|s| sidebar::row_index(&rows, s).is_some())
            .or_else(|| sidebar::default_sel(&rows));
        match prev {
            Some(s) => self.set_sel(s),
            None => self.sel = None,
        }
        debug_assert_ne!(self.screen(), Screen::Settings);
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::app_with_state;
    use crate::app::{App, Screen};
    use crate::protocol::ClientMsg;
    use crate::sidebar::Sel;
    use mimir_core::config_edit;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::path::PathBuf;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    /// A temp config file with `contents` (None: no file yet).
    fn temp_config(name: &str, contents: Option<&str>) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("mimir-tui-settings-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("config.toml");
        if let Some(c) = contents {
            std::fs::write(&p, c).unwrap();
        }
        p
    }

    fn settings_app(name: &str, contents: Option<&str>) -> App {
        let mut app = app_with_state();
        app.config_path = temp_config(name, contents);
        if let Ok(cfg) = config_edit::try_load(&app.config_path) {
            app.apply_config(&cfg);
        }
        app.notice = None;
        app.handle_key(key('g'));
        app.handle_key(key('s'));
        assert_eq!(app.screen(), Screen::Settings);
        app.outbox.clear();
        app
    }

    fn select(app: &mut App, k: &str) {
        app.settings.cursor = config_edit::settings()
            .iter()
            .position(|d| d.key == k)
            .unwrap();
    }

    #[test]
    fn g_s_opens_settings_and_esc_returns() {
        let mut app = app_with_state();
        let before = app.sel.clone();
        app.handle_key(key('g'));
        app.handle_key(key('s'));
        assert_eq!(app.sel, Some(Sel::Settings));
        assert_eq!(app.screen(), Screen::Settings);
        assert!(app.selected_project().is_none());
        // j/k move the settings cursor, not the sidebar.
        app.handle_key(key('j'));
        assert_eq!(app.settings.cursor, 1);
        assert_eq!(app.sel, Some(Sel::Settings));
        app.handle_key(key('k'));
        app.handle_key(key('k'));
        assert_eq!(app.settings.cursor, 0);
        // A state update keeps the page open.
        let st = app.state.clone();
        app.handle_server(crate::protocol::ServerMsg::State(st));
        assert_eq!(app.sel, Some(Sel::Settings));
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.sel, before);
    }

    #[test]
    fn editing_worker_slots_writes_config_and_reloads() {
        let mut app = settings_app("slots", Some("# my comment\nleader = \"ctrl-a\"\n"));
        select(&mut app, "factory.worker_slots");
        app.handle_key(key('e'));
        assert!(app.settings.editing.is_some());
        // Clear the prefilled value and type a new one.
        for _ in 0..4 {
            app.handle_key(code(KeyCode::Backspace));
        }
        app.handle_key(key('7'));
        app.handle_key(code(KeyCode::Enter));
        assert!(app.settings.editing.is_none(), "{:?}", app.settings.error);
        let text = std::fs::read_to_string(&app.config_path).unwrap();
        assert!(text.contains("# my comment"), "{text}");
        assert!(text.contains("worker_slots = 7"), "{text}");
        assert_eq!(app.default_slots, 7);
        assert_eq!(app.config.factory.worker_slots, 7);
        assert!(
            matches!(app.outbox.as_slice(), [ClientMsg::ReloadConfig]),
            "{:?}",
            app.outbox
        );
        let n = app.notice.as_ref().unwrap();
        assert!(
            !n.error && n.text.contains("saved factory.worker_slots"),
            "{}",
            n.text
        );
    }

    #[test]
    fn bad_input_leaves_file_untouched() {
        let original = "# keep\n[factory]\nworker_slots = 3\n";
        let mut app = settings_app("bad", Some(original));
        select(&mut app, "factory.worker_slots");
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(key('x'));
        app.handle_key(code(KeyCode::Enter));
        // Still editing, with the error shown.
        assert!(app.settings.editing.is_some());
        assert!(app.settings.error.is_some());
        assert!(app.notice.as_ref().is_some_and(|n| n.error));
        assert_eq!(std::fs::read_to_string(&app.config_path).unwrap(), original);
        assert!(app.outbox.is_empty());
        assert_eq!(app.default_slots, 3);
        // Esc cancels the edit.
        app.handle_key(code(KeyCode::Esc));
        assert!(app.settings.editing.is_none());
        assert_eq!(app.screen(), Screen::Settings);

        // An unparseable leader is rejected before writing.
        select(&mut app, "leader");
        app.handle_key(code(KeyCode::Enter));
        for c in "-nope".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Enter));
        assert!(app.settings.error.is_some());
        assert_eq!(std::fs::read_to_string(&app.config_path).unwrap(), original);
    }

    #[test]
    fn bool_toggles_and_choice_cycles() {
        let mut app = settings_app("bool", None);
        select(&mut app, "notifications");
        let was = app.config.notifications;
        app.handle_key(code(KeyCode::Enter));
        assert!(app.settings.editing.is_none());
        assert_eq!(app.config.notifications, !was);
        let text = std::fs::read_to_string(&app.config_path).unwrap();
        assert!(
            text.contains(&format!("notifications = {}", !was)),
            "{text}"
        );
        assert!(matches!(app.outbox.as_slice(), [ClientMsg::ReloadConfig]));

        select(&mut app, "factory.worker_permission_mode");
        let before = app.config.factory.worker_permission_mode.clone();
        app.handle_key(key('e'));
        assert_ne!(app.config.factory.worker_permission_mode, before);
    }

    #[test]
    fn reset_removes_the_key() {
        let mut app = settings_app("reset", Some("# c\n[factory]\nworker_slots = 9\n"));
        assert_eq!(app.default_slots, 9);
        select(&mut app, "factory.worker_slots");
        app.handle_key(key('x'));
        let text = std::fs::read_to_string(&app.config_path).unwrap();
        assert!(!text.contains("worker_slots"), "{text}");
        assert!(text.contains("# c"), "{text}");
        let default = crate::config::Config::default().factory.worker_slots;
        assert_eq!(app.default_slots, default);
        assert!(matches!(app.outbox.as_slice(), [ClientMsg::ReloadConfig]));
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("reset factory.worker_slots")
        );
    }

    #[test]
    fn saving_keys_applies_them() {
        // A leader change takes effect right away.
        let mut app = settings_app("leader", None);
        select(&mut app, "leader");
        app.handle_key(code(KeyCode::Enter));
        app.settings.editing.as_mut().unwrap().set("ctrl-a");
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.leader, crate::keymap::KeySpec::parse("ctrl-a").unwrap());
    }
}
