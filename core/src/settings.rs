//! User settings (stored under the `settings` key).

use serde::{Deserialize, Serialize};

use crate::ledger::{Category, Kind};
use crate::money::MAX_AMOUNT;

pub const SETTINGS_VERSION: u32 = 1;
pub const SETTINGS_KEY: &str = "settings";

/// Currency symbols offered. Amounts always have two decimal places.
pub const CURRENCIES: &[&str] = &["$", "€", "£", ""];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub version: u32,
    pub currency: String,
    /// What each category may cost in a month, in cents. Missing in records
    /// from before 0.3.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<(Category, u64)>,
}

impl Default for Settings {
    fn default() -> Self { Self { version: SETTINGS_VERSION, currency: CURRENCIES[0].into(), limits: Vec::new() } }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    Parse,
    NewerVersion(u32),
}

/// The record at the start, whatever stale bytes follow it.
fn first<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, SettingsError> {
    match serde_json::Deserializer::from_slice(bytes).into_iter::<T>().next() {
        Some(Ok(t)) => Ok(t),
        _ => Err(SettingsError::Parse),
    }
}

impl Settings {
    pub fn to_json(&self) -> Vec<u8> { serde_json::to_vec(self).expect("settings serialize") }

    pub fn from_json(bytes: &[u8]) -> Result<Self, SettingsError> {
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        #[derive(Deserialize)]
        struct Currency {
            currency: String,
        }
        // The version first: a newer record may have another shape.
        let v: Version = first(bytes)?;
        if v.version > SETTINGS_VERSION {
            return Err(SettingsError::NewerVersion(v.version));
        }
        let mut s: Settings = match first(bytes) {
            Ok(s) => s,
            // Damaged limits don't take the currency with them.
            Err(_) => Settings { currency: first::<Currency>(bytes)?.currency, ..Settings::default() },
        };
        if s.currency.chars().count() > 4 {
            s.currency = CURRENCIES[0].into();
        }
        for (c, n) in core::mem::take(&mut s.limits) {
            s.set_limit(c, n);
        }
        Ok(s)
    }

    /// The most to spend on `c` in a month, if there is a limit.
    pub fn limit(&self, c: Category) -> Option<u64> { self.limits.iter().find(|l| l.0 == c).map(|l| l.1) }

    /// Set a limit; 0 takes it away.
    pub fn set_limit(&mut self, c: Category, amount: u64) {
        self.limits.retain(|l| l.0 != c);
        if amount > 0 && c.valid_for(Kind::Expense) {
            self.limits.push((c, amount.min(MAX_AMOUNT)));
            self.limits.sort();
        }
    }

    /// Step through [`CURRENCIES`]; an unknown symbol moves to the first.
    pub fn cycle_currency(&mut self, delta: isize) {
        let n = CURRENCIES.len() as isize;
        let next = match CURRENCIES.iter().position(|c| *c == self.currency) {
            Some(i) => ((i as isize + delta) % n + n) % n,
            None => 0,
        };
        self.currency = CURRENCIES[next as usize].into();
    }

    pub fn currency_label(&self) -> &str {
        if self.currency.is_empty() {
            "(none)"
        } else {
            &self.currency
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_and_wraps() {
        let mut s = Settings::default();
        s.cycle_currency(-1);
        assert_eq!(s.currency, "");
        assert_eq!(s.currency_label(), "(none)");
        s.cycle_currency(1);
        assert_eq!(s.currency, "$");
        s.currency = "?".into();
        s.cycle_currency(1);
        assert_eq!(s.currency, "$");
    }

    #[test]
    fn json() {
        let s = Settings { version: 1, currency: "€".into(), limits: vec![] };
        assert_eq!(s.to_json(), r#"{"version":1,"currency":"€"}"#.as_bytes());
        assert_eq!(Settings::from_json(&s.to_json()), Ok(s));
        assert_eq!(Settings::from_json(br#"{"version":9,"currency":"$"}"#), Err(SettingsError::NewerVersion(9)));
        assert_eq!(Settings::from_json(b"nope"), Err(SettingsError::Parse));
        assert_eq!(Settings::from_json(br#"{"version":9,"money":[]}"#), Err(SettingsError::NewerVersion(9)));
    }

    #[test]
    fn limits_are_kept_and_checked() {
        let mut s = Settings::default();
        s.set_limit(Category::Shopping, 500);
        s.set_limit(Category::Food, u64::MAX);
        s.set_limit(Category::Salary, 5);
        assert_eq!(s.limits, [(Category::Food, MAX_AMOUNT), (Category::Shopping, 500)]);
        assert_eq!(Settings::from_json(&s.to_json()), Ok(s.clone()));
        s.set_limit(Category::Food, 0);
        assert_eq!(s.limit(Category::Food), None);
        let bad = br#"{"version":1,"currency":"$","limits":[["Food",0],["Bills",5],["Bills",7],["Gift",9]]}"#;
        assert_eq!(Settings::from_json(bad).unwrap().limits, [(Category::Bills, 7)]);
        let broken = br#"{"version":1,"currency":"x","limits":[["Fud",-1]]}"#;
        assert_eq!(Settings::from_json(broken).unwrap().currency, "x", "the currency survives");
    }
}
