//! Screen state machine. Pure: the app crate maps device keys to [`Input`],
//! performs the returned [`Effect`] against the PDDB, reports the outcome
//! with `on_persisted` / `on_deleted` / `on_delete_failed` /
//! `on_settings_saved`, and draws the public state.
//!
//! Every screen leaves on Backspace or F4 (the menu key `∴` never reaches
//! apps). On text fields Backspace deletes a character and cancels only once
//! the field is empty; F4 cancels, asking for a second press if something was
//! typed or changed.

use crate::date::{Date, YearMonth};
use crate::entropy::Entropy;
use crate::ledger::{newest_first, new_key, spent_by, Category, Kind, Transaction, MAX_DESC, RECORD_VERSION};
use crate::money::{amount_input_ok, amount_to_input, parse_amount};
use crate::settings::Settings;

/// Month shown when the clock isn't set and there is no data.
pub const FALLBACK_MONTH: YearMonth = YearMonth { year: 2026, month: 1 };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Backspace,
    F(u8),
    Char(char),
}

impl Input {
    fn is_back(self) -> bool { matches!(self, Input::Backspace | Input::F(4)) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Summary,
    List,
    View,
    Form,
    ConfirmDelete,
    Settings,
    /// Twelve months side by side.
    Year,
    /// Entries from any month, found by typing.
    Search,
}

/// Longest search text.
const MAX_QUERY: usize = 30;

#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Leave,
    /// Write the entry with this key (`Ui::entry`), then call `on_persisted`.
    Persist(String),
    /// Delete this PDDB key, then call `on_deleted` / `on_delete_failed`.
    Delete(String),
    /// Write `Ui::settings`, then call `on_settings_saved`.
    SaveSettings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    pub txn: Transaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Kind,
    Amount,
    Category,
    Date,
    Description,
    Save,
}

pub const FIELDS: [Field; 6] = [Field::Kind, Field::Amount, Field::Category, Field::Date, Field::Description, Field::Save];

impl Field {
    pub fn label(self) -> &'static str {
        match self {
            Field::Kind => "Type",
            Field::Amount => "Amount",
            Field::Category => "Category",
            Field::Date => "Date",
            Field::Description => "Note",
            Field::Save => "[ Save ]",
        }
    }

    fn index(self) -> usize { FIELDS.iter().position(|&f| f == self).unwrap_or(0) }
}

/// The add / edit form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    /// Key of the entry being edited; `None` for a new transaction.
    pub editing: Option<String>,
    pub kind: Kind,
    pub amount: String,
    pub category: Category,
    pub date: Date,
    pub description: String,
    pub field: Field,
}

impl Form {
    fn new(kind: Kind, date: Date) -> Self {
        Form {
            editing: None,
            kind,
            amount: String::new(),
            category: kind.default_category(),
            date,
            description: String::new(),
            field: Field::Amount,
        }
    }

    fn from_entry(e: &Entry) -> Self {
        Form {
            editing: Some(e.key.clone()),
            kind: e.txn.kind,
            amount: amount_to_input(e.txn.amount),
            category: e.txn.category,
            date: e.txn.date,
            description: e.txn.description.clone(),
            field: Field::Amount,
        }
    }
}

enum Pending {
    New(String),
    Edit(Entry),
    Settings(Settings),
}

pub struct Ui {
    pub screen: Screen,
    /// All loaded transactions, newest first.
    pub entries: Vec<Entry>,
    /// Month shown on the summary and list screens.
    pub month: YearMonth,
    /// Today's local date, if the device clock is set.
    pub today: Option<Date>,
    /// Selection within [`Ui::month_entries`].
    pub cursor: usize,
    pub form: Form,
    pub status: String,
    /// Stored records that couldn't be read (left untouched).
    pub unreadable: usize,
    pub settings: Settings,
    /// Row on the settings screen: the currency, then a limit per category.
    pub settings_row: usize,
    /// Limits as typed, one per expense category.
    pub limit_text: Vec<String>,
    /// Settings exist but couldn't be read; never overwrite them.
    pub settings_locked: bool,
    /// Key shown by View / ConfirmDelete.
    selected: Option<String>,
    pub query: String,
    /// What the search found: indices into `entries`, newest first.
    pub hits: Vec<usize>,
    pub hit_cursor: usize,
    /// Where View goes back to.
    view_from: Screen,
    form_from: Screen,
    confirm_from: Screen,
    settings_before: Option<Settings>,
    pending: Option<Pending>,
    /// F4 was pressed on a form with changes; a second F4 throws them away.
    discard_armed: bool,
    form_changed: bool,
}

impl Ui {
    pub fn new(today: Option<Date>) -> Self {
        let month = today.map(|d| d.year_month()).unwrap_or(FALLBACK_MONTH);
        Ui {
            screen: Screen::Summary,
            entries: Vec::new(),
            month,
            today,
            cursor: 0,
            form: Form::new(Kind::Expense, month.first_day()),
            status: String::new(),
            unreadable: 0,
            settings: Settings::default(),
            settings_row: 0,
            limit_text: Vec::new(),
            settings_locked: false,
            selected: None,
            query: String::new(),
            hits: Vec::new(),
            hit_cursor: 0,
            view_from: Screen::List,
            form_from: Screen::Summary,
            confirm_from: Screen::List,
            settings_before: None,
            pending: None,
            discard_armed: false,
            form_changed: false,
        }
    }

    /// Update today's date (call on start and on foreground). If the clock
    /// just became available, or the month on show was the current one, go to
    /// the month it is now.
    pub fn set_today(&mut self, today: Option<Date>) {
        let following = self.today.is_none_or(|d| self.month.contains(d)) && self.screen == Screen::Summary;
        if let Some(d) = today.filter(|d| following && !self.month.contains(*d)) {
            self.set_month(d.year_month());
        }
        self.today = today;
    }

    /// Replace all transactions (start, or after a basis change). Anything
    /// in progress is dropped so nothing from a locked basis lingers.
    pub fn set_entries(&mut self, mut entries: Vec<Entry>, unreadable: usize) {
        entries.sort_by(|a, b| newest_first(&a.txn, &b.txn));
        self.entries = entries;
        self.unreadable = unreadable;
        self.pending = None;
        self.selected = None;
        if self.today.is_none() && self.month == FALLBACK_MONTH {
            if let Some(e) = self.entries.first() {
                self.month = e.txn.date.year_month();
            }
        }
        if !matches!(self.screen, Screen::Summary | Screen::List | Screen::Settings | Screen::Year | Screen::Search) {
            self.form = Form::new(Kind::Expense, self.month.first_day());
            self.screen = Screen::Summary;
        }
        self.clamp_cursor();
        self.search();
    }

    /// Entries with every word of the query in their note, category or month.
    fn search(&mut self) {
        let words: Vec<String> = self.query.split_whitespace().map(str::to_lowercase).collect();
        let found = |t: &Transaction| {
            let text = format!("{} {} {}", t.description, t.category.label(), t.date.year_month()).to_lowercase();
            words.iter().all(|w| text.contains(w.as_str()))
        };
        self.hits = (0..self.entries.len()).filter(|&i| !words.is_empty() && found(&self.entries[i].txn)).collect();
        self.hit_cursor = self.hit_cursor.min(self.hits.len().saturating_sub(1));
    }

    fn open_search(&mut self) {
        self.query.clear();
        self.hit_cursor = 0;
        self.search();
        self.screen = Screen::Search;
    }

    fn key_search(&mut self, input: Input) -> Effect {
        match input {
            Input::F(4) => self.screen = Screen::Summary,
            Input::Up => self.hit_cursor = self.hit_cursor.saturating_sub(1),
            Input::Down => self.hit_cursor = (self.hit_cursor + 1).min(self.hits.len().saturating_sub(1)),
            Input::Enter => {
                if let Some(e) = self.hits.get(self.hit_cursor).map(|&i| &self.entries[i]) {
                    self.selected = Some(e.key.clone());
                    self.view_from = Screen::Search;
                    self.screen = Screen::View;
                }
            }
            Input::Backspace if self.query.is_empty() => self.screen = Screen::Summary,
            Input::Backspace | Input::Char(_) => {
                match input {
                    Input::Char(c) if !c.is_control() && self.query.chars().count() < MAX_QUERY => self.query.push(c),
                    Input::Backspace => drop(self.query.pop()),
                    _ => {}
                }
                self.hit_cursor = 0;
                self.search();
            }
            _ => {}
        }
        Effect::None
    }

    /// The months of the year on show.
    pub fn year_months(&self) -> [YearMonth; 12] { core::array::from_fn(|i| YearMonth { month: i as u8 + 1, ..self.month }) }

    fn key_year(&mut self, input: Input) -> Effect {
        match input {
            i if i.is_back() => self.screen = Screen::Summary,
            Input::Enter => self.screen = Screen::Summary,
            Input::Up => self.set_month(self.month.prev()),
            Input::Down => self.set_month(self.month.next()),
            // The same month of another year, if there is such a year.
            Input::Left => self.set_month(YearMonth::new(self.month.year - 1, self.month.month).unwrap_or(self.month)),
            Input::Right => self.set_month(YearMonth::new(self.month.year + 1, self.month.month).unwrap_or(self.month)),
            Input::Char('t' | 'T') => {
                if let Some(d) = self.today {
                    self.set_month(d.year_month());
                }
            }
            _ => {}
        }
        Effect::None
    }

    /// Settings as loaded: `Ok(None)` = none saved, `Err` = unreadable (kept
    /// read-only so the stored copy is never replaced).
    pub fn set_settings(&mut self, loaded: Result<Option<Settings>, ()>) {
        self.settings_before = None;
        match loaded {
            Ok(s) => {
                self.settings = s.unwrap_or_default();
                self.settings_locked = false;
            }
            Err(()) => {
                self.settings = Settings::default();
                self.settings_locked = true;
            }
        }
    }

    pub fn currency(&self) -> &str { &self.settings.currency }

    /// Indices into `entries` for the shown month, newest first.
    pub fn month_entries(&self) -> Vec<usize> {
        (0..self.entries.len()).filter(|&i| self.month.contains(self.entries[i].txn.date)).collect()
    }

    pub fn entry(&self, key: &str) -> Option<&Entry> { self.entries.iter().find(|e| e.key == key) }

    /// The entry under the list cursor.
    pub fn cursor_entry(&self) -> Option<&Entry> { self.month_entries().get(self.cursor).map(|&i| &self.entries[i]) }

    /// The entry shown by View / ConfirmDelete.
    pub fn selected(&self) -> Option<&Entry> { self.selected.as_deref().and_then(|k| self.entry(k)) }

    fn clamp_cursor(&mut self) { self.cursor = self.cursor.min(self.month_entries().len().saturating_sub(1)); }

    fn set_month(&mut self, m: YearMonth) {
        self.month = m;
        self.cursor = 0;
    }

    fn default_date(&self) -> Date {
        match self.today {
            Some(d) if self.month.contains(d) => d,
            _ => self.month.first_day(),
        }
    }

    /// Spending in the month before, to compare with. For the current month
    /// only up to today's day, which is returned too.
    pub fn month_before(&self) -> Option<(i64, Option<u8>)> {
        let prev = self.month.prev();
        let txns = || self.entries.iter().map(|e| &e.txn);
        if prev == self.month || !txns().any(|t| prev.contains(t.date)) {
            return None;
        }
        let day = self.today.filter(|d| self.month.contains(*d) && d.day < self.month.days()).map(|d| d.day);
        Some((spent_by(txns(), prev, day.unwrap_or(31)), day))
    }

    /// The same thing again a month on, ready to change and save.
    fn start_same_again(&mut self, e: Entry) {
        let date = e.txn.date.add_months(1);
        self.form = Form { editing: None, date, ..Form::from_entry(&e) };
        self.form_from = self.screen;
        self.screen = Screen::Form;
        self.status = "Same again, a month on. F1 saves it.".into();
    }

    fn start_add(&mut self, kind: Kind) {
        self.form = Form::new(kind, self.default_date());
        self.form_from = self.screen;
        self.screen = Screen::Form;
        self.status.clear();
    }

    pub fn on_key<E: Entropy + ?Sized>(&mut self, input: Input, entropy: &mut E) -> Effect {
        if self.pending.is_some() {
            return Effect::None; // waiting for the app to report a storage result
        }
        let form = self.screen == Screen::Form;
        if form && input == Input::F(4) && self.form_changed && !self.discard_armed {
            self.discard_armed = true;
            self.status = "Not saved yet. F4 again throws it away.".into();
            return Effect::None;
        }
        self.discard_armed = false;
        if !form {
            self.form_changed = false;
        }
        self.status.clear();
        let before = self.form.clone();
        let effect = self.route(input, entropy);
        if form {
            self.form_changed |= self.form != Form { field: self.form.field, ..before };
        }
        effect
    }

    fn route<E: Entropy + ?Sized>(&mut self, input: Input, entropy: &mut E) -> Effect {
        match self.screen {
            Screen::Summary => self.key_summary(input),
            Screen::List => self.key_list(input),
            Screen::View => self.key_view(input),
            Screen::Form => self.key_form(input, entropy),
            Screen::ConfirmDelete => self.key_confirm(input),
            Screen::Settings => self.key_settings(input),
            Screen::Year => self.key_year(input),
            Screen::Search => self.key_search(input),
        }
    }

    fn key_summary(&mut self, input: Input) -> Effect {
        match input {
            i if i.is_back() => return Effect::Leave,
            Input::Left => self.set_month(self.month.prev()),
            Input::Right => self.set_month(self.month.next()),
            Input::Enter | Input::Char('l') | Input::Char('L') => {
                self.clamp_cursor();
                self.screen = Screen::List;
            }
            Input::Char('y' | 'Y') => self.screen = Screen::Year,
            Input::Char('f' | 'F' | '/') => self.open_search(),
            Input::Char('i') | Input::Char('I') => self.start_add(Kind::Income),
            Input::Char('e') | Input::Char('E') => self.start_add(Kind::Expense),
            Input::Char('t') | Input::Char('T') => match self.today {
                Some(d) => self.set_month(d.year_month()),
                None => self.status = "Clock not set".into(),
            },
            Input::F(2) | Input::Char('s') | Input::Char('S') => {
                self.settings_before = Some(self.settings.clone());
                self.settings_row = 0;
                let typed = |c: &Category| self.settings.limit(*c).map_or(String::new(), amount_to_input);
                self.limit_text = Kind::Expense.categories().iter().map(typed).collect();
                self.screen = Screen::Settings;
            }
            _ => {}
        }
        Effect::None
    }

    fn key_list(&mut self, input: Input) -> Effect {
        let n = self.month_entries().len();
        match input {
            i if i.is_back() => self.screen = Screen::Summary,
            Input::Up => self.cursor = self.cursor.saturating_sub(1),
            Input::Down => {
                if self.cursor + 1 < n {
                    self.cursor += 1;
                }
            }
            Input::Left => self.set_month(self.month.prev()),
            Input::Right => self.set_month(self.month.next()),
            Input::Enter => {
                if let Some(k) = self.cursor_entry().map(|e| e.key.clone()) {
                    self.selected = Some(k);
                    self.view_from = Screen::List;
                    self.screen = Screen::View;
                }
            }
            Input::Char('i') | Input::Char('I') => self.start_add(Kind::Income),
            Input::Char('e') | Input::Char('E') => self.start_add(Kind::Expense),
            Input::Char('r') | Input::Char('R') => {
                if let Some(e) = self.cursor_entry().cloned() {
                    self.start_same_again(e);
                }
            }
            Input::Char('f' | 'F' | '/') => self.open_search(),
            Input::Char('d') | Input::Char('D') => {
                if let Some(k) = self.cursor_entry().map(|e| e.key.clone()) {
                    self.selected = Some(k);
                    self.confirm_from = Screen::List;
                    self.screen = Screen::ConfirmDelete;
                }
            }
            _ => {}
        }
        Effect::None
    }

    fn key_view(&mut self, input: Input) -> Effect {
        match input {
            i if i.is_back() || i == Input::Enter => self.screen = self.view_from,
            Input::Char('e') | Input::Char('E') => {
                if let Some(e) = self.selected() {
                    self.form = Form::from_entry(e);
                    self.form_from = Screen::View;
                    self.screen = Screen::Form;
                }
            }
            Input::Char('r') | Input::Char('R') => {
                if let Some(e) = self.selected().cloned() {
                    self.start_same_again(e);
                }
            }
            Input::Char('d') | Input::Char('D') => {
                self.confirm_from = Screen::View;
                self.screen = Screen::ConfirmDelete;
            }
            _ => {}
        }
        Effect::None
    }

    fn key_confirm(&mut self, input: Input) -> Effect {
        match input {
            Input::Char('y') | Input::Char('Y') => match self.selected.clone() {
                Some(k) if self.entry(&k).is_some() => Effect::Delete(k),
                _ => {
                    self.screen = Screen::List;
                    Effect::None
                }
            },
            _ => {
                self.screen = self.confirm_from;
                Effect::None
            }
        }
    }

    fn key_settings(&mut self, input: Input) -> Effect {
        // The text of the limit on this row, if it is one.
        let text = self.settings_row.checked_sub(1).and_then(|i| self.limit_text.get_mut(i));
        match (input, text) {
            (Input::Up, _) => {
                self.settings_row = self.settings_row.saturating_sub(1);
                Effect::None
            }
            (Input::Down, _) => {
                self.settings_row = (self.settings_row + 1).min(self.limit_text.len());
                Effect::None
            }
            (Input::Left | Input::Right | Input::Char(_), _) if self.settings_locked => {
                self.status = "Saved settings unreadable; left unchanged".into();
                Effect::None
            }
            (Input::Left | Input::Right, None) => {
                self.settings.cycle_currency(if input == Input::Left { -1 } else { 1 });
                Effect::None
            }
            (Input::Char(c), Some(text)) => {
                let longer = format!("{text}{c}");
                if amount_input_ok(&longer) {
                    *text = longer;
                } else {
                    self.status = "Digits and one . only, like 150 or 99.50".into();
                }
                Effect::None
            }
            (Input::Backspace, Some(text)) if !text.is_empty() => {
                text.pop();
                Effect::None
            }
            (i, _) if i.is_back() || i == Input::Enter => {
                self.screen = Screen::Summary;
                if !self.settings_locked {
                    for (c, text) in Kind::Expense.categories().iter().zip(&self.limit_text) {
                        self.settings.set_limit(*c, parse_amount(text).unwrap_or(0));
                    }
                }
                match self.settings_before.take() {
                    Some(old) if old != self.settings && !self.settings_locked => {
                        self.pending = Some(Pending::Settings(old));
                        Effect::SaveSettings
                    }
                    _ => Effect::None,
                }
            }
            _ => Effect::None,
        }
    }

    fn cancel_form(&mut self) {
        self.screen = if self.form.editing.is_some() { Screen::View } else { self.form_from };
    }

    /// What the keys do on the selected field of the form.
    pub fn field_hint(&self) -> &'static str {
        match self.form.field {
            Field::Amount => "Type an amount, like 12.50",
            Field::Kind | Field::Category => "←→ change",
            Field::Date => "←→ a day   [ ] a month",
            Field::Description => "Type a note, if you like",
            Field::Save => "Enter saves",
        }
    }

    fn key_form<E: Entropy + ?Sized>(&mut self, input: Input, entropy: &mut E) -> Effect {
        let f = &mut self.form;
        match input {
            Input::F(4) => self.cancel_form(),
            Input::F(1) => return self.save_form(entropy),
            Input::Up => f.field = FIELDS[f.field.index().saturating_sub(1)],
            Input::Down => f.field = FIELDS[(f.field.index() + 1).min(FIELDS.len() - 1)],
            Input::Backspace => match f.field {
                Field::Amount if !f.amount.is_empty() => {
                    f.amount.pop();
                }
                Field::Description if !f.description.is_empty() => {
                    f.description.pop();
                }
                Field::Amount if f.description.is_empty() => self.cancel_form(),
                // Anywhere else it steps back, so a stray press loses nothing.
                _ => f.field = FIELDS[f.field.index().saturating_sub(1)],
            },
            Input::Left | Input::Right => {
                let d: isize = if input == Input::Left { -1 } else { 1 };
                match f.field {
                    Field::Kind => toggle_kind(f),
                    Field::Category => f.category = f.category.cycle(f.kind, d),
                    Field::Date => f.date = f.date.add_days(d as i64),
                    _ => {}
                }
            }
            Input::Enter => match f.field {
                Field::Kind => toggle_kind(f),
                Field::Category => f.category = f.category.cycle(f.kind, 1),
                Field::Save => return self.save_form(entropy),
                _ => f.field = FIELDS[f.field.index() + 1],
            },
            Input::Char(c) => match f.field {
                Field::Amount => {
                    let mut candidate = f.amount.clone();
                    candidate.push(c);
                    if amount_input_ok(&candidate) {
                        f.amount = candidate;
                    } else {
                        // Say why: a comma dropped in silence turned 12,50 into 1250.
                        self.status = match c {
                            ',' => "Use . before the cents, and no commas",
                            '0'..='9' if f.amount.contains('.') => "Only two digits after the point",
                            '0'..='9' => "That's the most one entry can hold",
                            _ => "Digits and one . only",
                        }
                        .into();
                    }
                }
                Field::Description => {
                    if !c.is_control() && f.description.chars().count() < MAX_DESC {
                        f.description.push(c);
                    }
                }
                Field::Date => match c {
                    '[' => f.date = f.date.add_months(-1),
                    ']' => f.date = f.date.add_months(1),
                    _ => {}
                },
                _ => {}
            },
            Input::F(_) => {}
        }
        Effect::None
    }

    fn save_form<E: Entropy + ?Sized>(&mut self, entropy: &mut E) -> Effect {
        let amount = match parse_amount(&self.form.amount) {
            Ok(0) => {
                self.status = "Amount must be more than 0".into();
                self.form.field = Field::Amount;
                return Effect::None;
            }
            Ok(a) => a,
            Err(e) => {
                self.status = e.message().into();
                self.form.field = Field::Amount;
                return Effect::None;
            }
        };
        let mut f = self.form.clone();
        f.description = f.description.trim().to_string();
        let key = match &f.editing {
            Some(k) => {
                let Some(idx) = self.entries.iter().position(|e| &e.key == k) else {
                    self.status = "That transaction is gone".into();
                    self.screen = Screen::List;
                    return Effect::None;
                };
                let old = self.entries[idx].clone();
                let t = &mut self.entries[idx].txn;
                t.kind = f.kind;
                t.amount = amount;
                t.category = f.category;
                t.date = f.date;
                t.description = f.description.clone();
                self.pending = Some(Pending::Edit(old));
                k.clone()
            }
            None => {
                let Some(key) = self.fresh_key(entropy) else {
                    self.status = "TRNG error: not saved".into();
                    return Effect::None;
                };
                let seq = self.entries.iter().map(|e| e.txn.seq).max().map_or(1, |m| m.saturating_add(1));
                self.entries.push(Entry {
                    key: key.clone(),
                    txn: Transaction {
                        version: RECORD_VERSION,
                        seq,
                        kind: f.kind,
                        amount,
                        category: f.category,
                        date: f.date,
                        description: f.description.clone(),
                    },
                });
                self.pending = Some(Pending::New(key.clone()));
                key
            }
        };
        self.entries.sort_by(|a, b| newest_first(&a.txn, &b.txn));
        self.month = f.date.year_month();
        self.cursor = self.month_entries().iter().position(|&i| self.entries[i].key == key).unwrap_or(0);
        self.screen = Screen::List;
        Effect::Persist(key)
    }

    /// A random key not already in use. A repeat means the TRNG is stuck
    /// (or astronomically unlucky); after a few tries, give up rather than
    /// overwrite an existing record.
    fn fresh_key<E: Entropy + ?Sized>(&self, entropy: &mut E) -> Option<String> {
        for _ in 0..4 {
            let k = new_key(entropy).ok()?;
            if self.entry(&k).is_none() {
                return Some(k);
            }
        }
        None
    }

    /// Result of an `Effect::Persist`. On failure the change is rolled back
    /// and the form is reopened with the user's input intact.
    pub fn on_persisted(&mut self, result: Result<(), &str>) {
        let Some(p) = self.pending.take() else { return };
        match result {
            Ok(()) => self.status = "Saved".into(),
            Err(why) => {
                match p {
                    Pending::New(k) => self.entries.retain(|e| e.key != k),
                    Pending::Edit(old) => {
                        if let Some(e) = self.entries.iter_mut().find(|e| e.key == old.key) {
                            *e = old;
                        }
                    }
                    Pending::Settings(_) => {}
                }
                self.entries.sort_by(|a, b| newest_first(&a.txn, &b.txn));
                self.clamp_cursor();
                self.status = format!("Not saved: {why}");
                self.form_changed = true;
                self.screen = Screen::Form;
            }
        }
    }

    /// The PDDB key is gone: drop the entry.
    pub fn on_deleted(&mut self, key: &str) {
        self.entries.retain(|e| e.key != key);
        self.selected = None;
        self.screen = if self.confirm_from == Screen::View { self.view_from } else { Screen::List };
        self.status = "Deleted".into();
        self.clamp_cursor();
        self.search();
    }

    pub fn on_delete_failed(&mut self, why: &str) {
        self.screen = self.confirm_from;
        self.status = format!("Delete failed: {why}");
    }

    /// Result of `Effect::SaveSettings`. On failure the old settings return.
    pub fn on_settings_saved(&mut self, result: Result<(), &str>) {
        if let Some(Pending::Settings(old)) = self.pending.take() {
            if let Err(why) = result {
                self.settings = old;
                self.status = format!("Settings not saved: {why}");
            }
        }
    }
}

fn toggle_kind(f: &mut Form) {
    f.kind = f.kind.toggled();
    if !f.category.valid_for(f.kind) {
        f.category = f.kind.default_category();
    }
}

#[cfg(test)]
mod tests;
