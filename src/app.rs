//! Drawing, storage and clock plumbing for Budget Ledger. All decisions are
//! made by `budget_core::Ui`; this file maps keys to it, carries out its
//! effects against the PDDB, and draws its state.

use budget_core::ledger::{category_totals, is_txn_key, month_totals, totals};
use budget_core::money::format_amount;
use budget_core::settings::{SettingsError, SETTINGS_KEY};
use budget_core::ui::FIELDS;
use budget_core::{Date, Effect, Entropy, EntropyError, Entry, Field, Input, Kind, Screen, Settings, Transaction, Ui};
use core::fmt::Write;

use gam::menu::{PixelColor, Point, TextBounds, TextView};
use gam::GlyphStyle;
use precursor_appkit::keys::Key;
use precursor_appkit::layout::ListState;
use precursor_appkit::rng::Trng;
use precursor_appkit::screen::{Screen as Canvas, MARGIN};
use precursor_appkit::store::Store;

/// PDDB dictionary: one key per transaction (`t.<16 hex>`) plus `settings`.
pub const DICT: &str = "budget.ledger";

#[derive(PartialEq, Eq)]
pub enum Action {
    Stay,
    Leave,
}

/// The hardware TRNG as a fallible entropy source (names new records).
struct TrngSource<'a>(&'a Trng);

impl Entropy for TrngSource<'_> {
    fn try_u32(&mut self) -> Result<u32, EntropyError> { self.0.try_u32().map_err(|_| EntropyError) }
}

fn to_input(key: Key) -> Input {
    match key {
        Key::Up => Input::Up,
        Key::Down => Input::Down,
        Key::Left => Input::Left,
        Key::Right => Input::Right,
        Key::Enter => Input::Enter,
        Key::Backspace => Input::Backspace,
        Key::F(n) => Input::F(n),
        Key::Char(c) => Input::Char(c),
    }
}

pub struct App {
    canvas: Canvas,
    store: Store,
    trng: Trng,
    clock: llio::LocalTime,
    ui: Ui,
    list: ListState,
    visible_rows: usize,
}

/// `Store::write_bytes` deletes the old record first, so a write that fails
/// (a full store) would lose it. Put the old one back if that happens.
fn write_or_restore(store: &Store, key: &str, bytes: &[u8]) -> std::io::Result<()> {
    let old = store.read_bytes(key)?;
    store.write_bytes(key, bytes).inspect_err(|_| {
        if let Some(old) = old {
            store.write_bytes(key, &old).ok();
        }
    })
}

impl App {
    pub fn new(xns: &xous_names::XousNames, canvas: Canvas, store: Store) -> Self {
        let trng = Trng::new(xns).expect("can't connect to TRNG");
        let mut clock = llio::LocalTime::new();
        let today = clock.get_local_time_ms().map(Date::from_epoch_ms);
        let mut app =
            Self { canvas, store, trng, clock, ui: Ui::new(today), list: ListState::default(), visible_rows: 1 };
        app.reload();
        app
    }

    pub fn screen(&self) -> &Canvas { &self.canvas }

    /// (Re)load every record. Runs at start and whenever a basis is locked or
    /// unlocked, so data from a locked basis leaves memory and the screen.
    pub fn reload(&mut self) {
        let mut entries = Vec::new();
        let mut unreadable = 0;
        match self.store.keys() {
            Ok(names) => {
                for name in names.into_iter().filter(|n| is_txn_key(n)) {
                    match self.store.read_bytes(&name) {
                        Ok(Some(bytes)) => match Transaction::from_json(&bytes) {
                            Ok(txn) => entries.push(Entry { key: name, txn }),
                            Err(e) => {
                                log::warn!("record {} unreadable: {:?}", name, e);
                                unreadable += 1;
                            }
                        },
                        Ok(None) => {}
                        Err(e) => {
                            log::warn!("couldn't read {}: {:?}", name, e.kind());
                            unreadable += 1;
                        }
                    }
                }
            }
            Err(e) => {
                log::error!("couldn't list records: {:?}", e.kind());
                self.ui.status = "Couldn't read the ledger".into();
            }
        }
        self.ui.set_entries(entries, unreadable);
        let settings = match self.store.read_bytes(SETTINGS_KEY) {
            Ok(None) => Ok(None),
            Ok(Some(b)) => match Settings::from_json(&b) {
                Ok(s) => Ok(Some(s)),
                // Damaged: start over with the currency. Newer: leave it alone.
                Err(SettingsError::Parse) => Ok(None),
                Err(e) => {
                    log::warn!("settings unreadable: {:?}", e);
                    Err(())
                }
            },
            Err(e) => {
                log::warn!("couldn't read settings: {:?}", e.kind());
                Err(())
            }
        };
        self.ui.set_settings(settings);
    }

    pub fn on_key(&mut self, key: Key) -> Action {
        match self.ui.on_key(to_input(key), &mut TrngSource(&self.trng)) {
            Effect::None => {}
            Effect::Leave => return Action::Leave,
            Effect::Persist(k) => {
                let result = match self.ui.entry(&k) {
                    Some(e) => write_or_restore(&self.store, &e.key, &e.txn.to_json()),
                    None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "record gone")),
                };
                match result {
                    Ok(()) => self.ui.on_persisted(Ok(())),
                    Err(e) => {
                        log::error!("persist failed: {:?}", e.kind());
                        self.ui.on_persisted(Err("storage is full or failing"));
                    }
                }
            }
            Effect::Delete(k) => match self.store.delete(&k) {
                Ok(()) => self.ui.on_deleted(&k),
                Err(e) => {
                    log::error!("delete failed: {:?}", e.kind());
                    self.ui.on_delete_failed(&e.kind().to_string());
                }
            },
            Effect::SaveSettings => match write_or_restore(&self.store, SETTINGS_KEY, &self.ui.settings.to_json()) {
                Ok(()) => self.ui.on_settings_saved(Ok(())),
                Err(e) => {
                    log::error!("settings save failed: {:?}", e.kind());
                    self.ui.on_settings_saved(Err("storage is full or failing"));
                }
            },
        }
        Action::Stay
    }

    /// Re-read the clock (it may have been set, or the date changed) and redraw.
    pub fn on_foreground(&mut self) {
        let today = self.clock.get_local_time_ms().map(Date::from_epoch_ms);
        self.ui.set_today(today);
        self.canvas.refresh_size();
        self.draw();
    }

    fn money(&self, minor: i64) -> String { format_amount(minor, self.ui.currency()) }

    fn footer_and_status(&self, hint: &str) -> isize {
        let mut bottom = self.canvas.footer(hint);
        let h = self.canvas.line_height(GlyphStyle::Small);
        if !self.ui.status.is_empty() {
            self.canvas.text(bottom - h, GlyphStyle::Small, &self.ui.status);
            bottom -= h;
        }
        if self.ui.unreadable > 0 {
            let msg = format!("Couldn't read {} saved entries. They were left alone.", self.ui.unreadable);
            self.canvas.text(bottom - h, GlyphStyle::Small, &msg);
            bottom -= h;
        }
        bottom
    }

    pub fn draw(&mut self) {
        self.canvas.clear();
        match self.ui.screen {
            Screen::Summary => self.draw_summary(),
            Screen::List => self.draw_list(),
            Screen::View => self.draw_view(),
            Screen::Form => self.draw_form(),
            Screen::ConfirmDelete => self.draw_confirm(),
            Screen::Settings => self.draw_settings(),
        }
        self.canvas.flush();
    }

    /// Text ending at the right margin. Draw it before anything else on the line.
    fn right(&self, y: isize, style: GlyphStyle, text: &str) {
        let w = self.canvas.size().x;
        let mut tv = TextView::new(self.canvas.gid(), TextBounds::GrowableFromTr(Point::new(w - MARGIN - 4, y), 200));
        tv.style = style;
        tv.clear_area = false;
        tv.draw_border = false;
        tv.margin = Point::new(0, 0);
        write!(tv.text, "{text}").ok();
        self.canvas.gam().post_textview(&mut tv).ok();
    }

    /// Text from `x`, on a line that already has something at the right.
    fn left(&self, x: isize, y: isize, right: isize, style: GlyphStyle, text: &str) {
        self.canvas.text_in(Point::new(x, y), Point::new(right, y + self.canvas.line_height(style)), style, text);
    }

    fn draw_summary(&self) {
        let month = self.ui.month;
        let c = &self.canvas;
        let w = c.size().x;
        let mut y = c.header(&format!("Budget · {month}")) + 6;
        let bottom = self.footer_and_status("←→ month · E spend · I earn · Enter list · S limits");
        let txns = self.ui.entries.iter().map(|e| &e.txn);
        let t = month_totals(txns.clone(), month);
        let (small, reg, bold) =
            (c.line_height(GlyphStyle::Small), c.line_height(GlyphStyle::Regular), c.line_height(GlyphStyle::Bold));
        // The answer first: what is left of the month.
        let net = self.money(t.net());
        let style = if net.chars().count() <= 14 { GlyphStyle::ExtraLarge } else { GlyphStyle::Bold };
        let big = c.line_height(style);
        c.text_centered(Point::new(MARGIN, y), Point::new(w - MARGIN, y + small), GlyphStyle::Small, if t.net() < 0 { "overspent this month" } else { "left this month" });
        y += small + 4;
        c.text_centered(Point::new(MARGIN, y), Point::new(w - MARGIN, y + big), style, &net);
        y += big + 8;
        for (label, v) in [("Income", t.income), ("Spending", t.expense)] {
            self.right(y, GlyphStyle::Regular, &self.money(v));
            self.left(MARGIN, y, 90, GlyphStyle::Regular, label);
            y += reg + 4;
        }
        if let Some((spent, day)) = self.ui.month_before() {
            let label = match day {
                Some(d) => format!("Last month, by day {d}"),
                None => "The month before".into(),
            };
            self.right(y, GlyphStyle::Small, &self.money(spent));
            self.left(MARGIN, y, 170, GlyphStyle::Small, &label);
            y += small + 4;
        }
        let all = totals(txns.clone());
        let all_y = bottom - small;
        self.right(all_y, GlyphStyle::Small, &self.money(all.net()));
        self.left(MARGIN, all_y, 150, GlyphStyle::Small, "Balance, all months");
        y += 4;
        c.line(Point::new(MARGIN, y), Point::new(w - MARGIN, y));
        y += 6;
        let mut cats = category_totals(txns, month, Kind::Expense);
        let most = cats.first().map_or(1, |c| c.1.max(1));
        for (cat, _) in &self.ui.settings.limits {
            if t.count > 0 && !cats.iter().any(|c| c.0 == *cat) {
                cats.push((*cat, 0));
            }
        }
        if cats.is_empty() {
            let text = if t.count == 0 { "Nothing yet. E adds spending, I adds income." } else { "Nothing spent this month." };
            c.text(y, GlyphStyle::Regular, text);
            return;
        }
        self.right(y, GlyphStyle::Small, &if t.count == 1 { "1 entry".to_string() } else { format!("{} entries", t.count) });
        self.left(MARGIN, y, 200, GlyphStyle::Bold, "Where it went");
        y += bold + 4;
        for (cat, sum) in cats {
            if y + reg + 10 > all_y {
                break;
            }
            let limit = self.ui.settings.limit(cat).map(|l| l as i64);
            let text = match limit {
                Some(l) if sum > l => format!("{}, {} over", self.money(sum), self.money(sum - l)),
                Some(l) => format!("{} of {}", self.money(sum), self.money(l)),
                None => self.money(sum),
            };
            // Long amounts would run into the name.
            self.right(y, if text.chars().count() > 26 { GlyphStyle::Small } else { GlyphStyle::Regular }, &text);
            self.left(MARGIN, y, 84, GlyphStyle::Regular, cat.label());
            // With a limit the frame is the limit. Without, bars compare the
            // categories; the longest is the largest.
            let full = w - 2 * MARGIN - 4;
            let len = (full as i64).saturating_mul(sum.min(limit.unwrap_or(sum))) / limit.unwrap_or(most).max(1);
            if limit.is_some() {
                c.frame(Point::new(MARGIN, y + reg), Point::new(MARGIN + full, y + reg + 6), 1);
            }
            c.fill(Point::new(MARGIN, y + reg + 1), Point::new(MARGIN + len.max(1) as isize, y + reg + 5), PixelColor::Dark);
            y += reg + 12;
        }
    }

    fn draw_list(&mut self) {
        let idx = self.ui.month_entries();
        let top = self.canvas.header(&format!("{} ({})", self.ui.month, idx.len()));
        let mut bottom = self.footer_and_status("Enter view · E spend · I earn · R same again · D delete");
        if idx.is_empty() {
            self.canvas.text(top + 6, GlyphStyle::Regular, "Nothing yet. E adds spending, I adds income.");
            return;
        }
        let clip = |s: &str, most: usize| {
            if s.chars().count() > most { format!("{}…", s.chars().take(most - 1).collect::<String>()) } else { s.to_string() }
        };
        let labels: Vec<String> = idx
            .iter()
            .map(|&i| {
                let t = &self.ui.entries[i].txn;
                // Long amounts take room from the note.
                let most = 22 - self.money(t.amount as i64).chars().count().saturating_sub(9).min(12);
                format!("{:02}  {}", t.date.day, if t.description.is_empty() { t.category.label().into() } else { clip(&t.description, most) })
            })
            .collect();
        let small = self.canvas.line_height(GlyphStyle::Small);
        if let Some(e) = self.ui.cursor_entry() {
            let t = &e.txn;
            let text = if t.description.is_empty() { t.category.label().to_string() } else { format!("{}: {}", t.category.label(), t.description) };
            self.canvas.text(bottom - small, GlyphStyle::Small, &text);
            bottom -= small + 2;
        }
        self.list.selected = self.ui.cursor;
        self.list.clamp(labels.len(), self.visible_rows);
        self.visible_rows = self.canvas.list(top, bottom, &labels, &self.list).max(1);
        let row_h = self.canvas.line_height(GlyphStyle::Regular) + 4;
        for (row, i) in self.list.visible_range(labels.len(), self.visible_rows).enumerate() {
            let t = &self.ui.entries[idx[i]].txn;
            let amount = format!("{}{}", t.kind.sign(), self.money(t.amount as i64));
            self.right(top + row as isize * row_h + 2, GlyphStyle::Regular, &amount);
        }
    }

    fn long_date(&self, d: Date) -> String {
        const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
        let today = if self.ui.today == Some(d) { " · today" } else { "" };
        format!("{} {} {}{today}", DAYS[d.weekday() as usize], d.day, d.year_month())
    }

    fn draw_view(&self) {
        let mut y = self.canvas.header("Transaction");
        self.footer_and_status("E edit · R same again next month · D delete · F4 back");
        let Some(e) = self.ui.selected() else { return };
        let t = &e.txn;
        let rows = [
            ("Type", t.kind.label().to_string()),
            ("Amount", self.money(t.amount as i64)),
            ("Category", t.category.label().to_string()),
            ("Date", self.long_date(t.date)),
            ("Note", if t.description.is_empty() { "-".into() } else { t.description.clone() }),
        ];
        for (label, value) in rows {
            let h = self.canvas.line_height(GlyphStyle::Regular);
            self.left(MARGIN, y, 90, GlyphStyle::Regular, label);
            y += self.canvas.text_in(Point::new(96, y), Point::new(self.canvas.size().x - MARGIN, y + 2 * h), GlyphStyle::Regular, &value).max(h) + 6;
        }
        if let Ok(Some(basis)) = self.store.basis_of(&e.key) {
            self.canvas.text(y + 6, GlyphStyle::Small, &format!("Stored in basis: {basis}"));
        }
    }

    fn draw_form(&self) {
        let f = &self.ui.form;
        let title = match (&f.editing, f.kind) {
            (Some(_), _) => "Edit transaction",
            (None, Kind::Income) => "New income",
            (None, Kind::Expense) => "New expense",
        };
        let mut y = self.canvas.header(title);
        self.footer_and_status("↑↓ field · F1 save · F4 cancel");
        for field in FIELDS {
            let value = match field {
                Field::Kind => f.kind.label().to_string(),
                Field::Amount => format!("{}{}", self.ui.currency(), f.amount),
                Field::Category => f.category.label().to_string(),
                Field::Date => self.long_date(f.date),
                Field::Description => f.description.clone(),
                Field::Save => String::new(),
            };
            let here = f.field == field;
            let marker = if here { "▸" } else { " " };
            let cursor = if here && matches!(field, Field::Amount | Field::Description) { "_" } else { "" };
            let (w, h) = (self.canvas.size().x, self.canvas.line_height(GlyphStyle::Regular));
            self.left(MARGIN + 2, y, 92, GlyphStyle::Regular, &format!("{marker} {}", field.label()));
            // A long note wraps rather than hiding what is being typed.
            let tall = if field == Field::Description { 2 * h } else { h };
            if field != Field::Save {
                self.canvas.text_in(Point::new(96, y), Point::new(w - MARGIN, y + tall), GlyphStyle::Regular, &format!("{value}{cursor}"));
            }
            y += tall + 6;
        }
        y += 8;
        y += self.canvas.text(y, GlyphStyle::Small, self.ui.field_hint()) + 4;
        let basis = match &f.editing {
            Some(k) => self.store.basis_of(k).ok().flatten(),
            None => self.store.target_basis(),
        };
        let basis = basis.unwrap_or_else(|| "?".into());
        self.canvas.text(y, GlyphStyle::Small, &format!("Saves to basis: {basis}"));
    }

    fn draw_confirm(&self) {
        let mut y = self.canvas.header("Delete transaction?");
        self.footer_and_status("Y delete · any other key cancels");
        let Some(e) = self.ui.selected() else { return };
        let t = &e.txn;
        let line = format!("{} {}{} {}", t.date, t.kind.sign(), self.money(t.amount as i64), t.category.label());
        y += self.canvas.text(y, GlyphStyle::Regular, &line);
        self.canvas.text(y + 6, GlyphStyle::Small, "This can't be undone.");
    }

    fn draw_settings(&self) {
        let mut y = self.canvas.header("Settings");
        let row = self.ui.settings_row;
        self.footer_and_status(if row == 0 { "←→ currency · ↑↓ move · Enter done" } else { "Type a limit · ↑↓ move · Enter done" });
        let (w, reg, small) = (self.canvas.size().x, self.canvas.line_height(GlyphStyle::Regular), self.canvas.line_height(GlyphStyle::Small));
        let line = |y: isize, here: bool, label: &str, value: &str| {
            self.left(MARGIN + 2, y, 150, GlyphStyle::Regular, &format!("{} {label}", if here { "▸" } else { " " }));
            self.left(156, y, w - MARGIN, GlyphStyle::Regular, value);
        };
        line(y, row == 0, "Currency", self.ui.settings.currency_label());
        y += reg + 4;
        y += self.canvas.text(y, GlyphStyle::Small, "  Only the sign. Amounts always have two decimals.") + 12;
        y += self.canvas.text(y, GlyphStyle::Bold, "Most to spend in a month") + 6;
        for (i, (cat, text)) in Kind::Expense.categories().iter().zip(&self.ui.limit_text).enumerate() {
            let here = row == i + 1;
            let value = match (here, text.is_empty()) {
                (true, _) => format!("{}{text}_", self.ui.currency()),
                (_, true) => "no limit".into(),
                _ => format!("{}{text}", self.ui.currency()),
            };
            line(y, here, cat.label(), &value);
            y += reg + 6;
        }
        self.canvas.para(y + 6, y + 6 + 3 * small, GlyphStyle::Small, "The summary shows how much of each limit is used. Leave one empty for no limit.");
    }
}
