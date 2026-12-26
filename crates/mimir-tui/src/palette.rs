//! The command palette: runs first (fuzzy by short id, title, project), then actions on
//! the selected run, then global commands. Tab scopes runs to the current project; a
//! leading `>` shows commands only.

use crate::keymap::Action;
use crate::model::Id;
use crate::widgets::{PickerOutcome, TextInput, fuzzy_filter};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteItem {
    /// Open this run.
    Run(Id),
    /// Run an action (run actions apply to the selected run).
    Action(Action),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Runs,
    RunActions,
    Commands,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Section::Runs => "Runs",
            Section::RunActions => "Actions on this run",
            Section::Commands => "Commands",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PaletteRun {
    pub id: Id,
    pub project_id: Id,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct Palette {
    pub query: TextInput,
    /// Tab-scoped to this project.
    pub scoped: bool,
    /// The project Tab scopes to (the current one), if any.
    pub scope_project: Option<(Id, String)>,
    pub runs: Vec<PaletteRun>,
    /// Title of the selected run, for the section header.
    pub run_title: Option<String>,
    pub run_actions: Vec<(String, Action)>,
    pub commands: Vec<(String, Action)>,
    /// Filtered entries in display order.
    pub entries: Vec<(Section, String, PaletteItem)>,
    pub cursor: usize,
}

impl Palette {
    pub fn new(
        runs: Vec<PaletteRun>,
        run_title: Option<String>,
        run_actions: Vec<(String, Action)>,
        commands: Vec<(String, Action)>,
        scope_project: Option<(Id, String)>,
    ) -> Palette {
        let mut p = Palette {
            query: TextInput::default(),
            scoped: false,
            scope_project,
            runs,
            run_title,
            run_actions,
            commands,
            entries: vec![],
            cursor: 0,
        };
        p.refilter();
        p
    }

    pub fn commands_only(&self) -> bool {
        self.query.value().starts_with('>')
    }

    fn refilter(&mut self) {
        let raw = self.query.value();
        let commands_only = raw.starts_with('>');
        let q = raw.trim_start_matches('>').trim_start().to_string();
        let mut entries = vec![];
        if !commands_only {
            let scope = self
                .scope_project
                .as_ref()
                .filter(|_| self.scoped)
                .map(|(id, _)| id.clone());
            let runs: Vec<&PaletteRun> = self
                .runs
                .iter()
                .filter(|r| scope.as_ref().is_none_or(|p| &r.project_id == p))
                .collect();
            let labels: Vec<&str> = runs.iter().map(|r| r.label.as_str()).collect();
            for i in fuzzy_filter(&q, &labels) {
                entries.push((
                    Section::Runs,
                    runs[i].label.clone(),
                    PaletteItem::Run(runs[i].id.clone()),
                ));
            }
        }
        for (section, list) in [
            (Section::RunActions, &self.run_actions),
            (Section::Commands, &self.commands),
        ] {
            let labels: Vec<&str> = list.iter().map(|(l, _)| l.as_str()).collect();
            for i in fuzzy_filter(&q, &labels) {
                entries.push((section, list[i].0.clone(), PaletteItem::Action(list[i].1)));
            }
        }
        self.entries = entries;
        self.cursor = 0;
    }

    pub fn paste(&mut self, s: &str) {
        self.query.insert_str(s);
        self.refilter();
    }

    pub fn selected(&self) -> Option<&PaletteItem> {
        self.entries.get(self.cursor).map(|(_, _, i)| i)
    }

    pub fn handle_key(&mut self, ev: &KeyEvent) -> PickerOutcome<PaletteItem> {
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.entries.len();
        match ev.code {
            KeyCode::Esc => return PickerOutcome::Cancel,
            KeyCode::Char('k') if ctrl => return PickerOutcome::Cancel,
            KeyCode::Enter => {
                return match self.selected() {
                    Some(t) => PickerOutcome::Chosen(t.clone()),
                    None => PickerOutcome::Continue,
                };
            }
            KeyCode::Tab => {
                if self.scope_project.is_some() {
                    self.scoped = !self.scoped;
                    self.refilter();
                }
            }
            KeyCode::Down => self.cursor = if n == 0 { 0 } else { (self.cursor + 1) % n },
            KeyCode::Char('n' | 'j') if ctrl => {
                self.cursor = if n == 0 { 0 } else { (self.cursor + 1) % n }
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.cursor = if n == 0 { 0 } else { (self.cursor + n - 1) % n }
            }
            KeyCode::Char('p') if ctrl => {
                self.cursor = if n == 0 { 0 } else { (self.cursor + n - 1) % n }
            }
            _ => {
                let before = self.query.value();
                if self.query.handle_key(ev) && self.query.value() != before {
                    self.refilter();
                }
            }
        }
        PickerOutcome::Continue
    }
}
