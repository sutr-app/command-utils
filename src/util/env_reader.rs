use crate::util::setting_range::SettingRange;
use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Display;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

/// Environment variables, and the rules for reading a setting from them.
///
/// An empty variable counts as not set, as when its value is commented out, except for
/// [`EnvReader::raw_text`] and [`EnvReader::raw_text_or_none`]. The spaces around a number or a
/// switch do not count.
///
/// What happens to a value that cannot be read is up to the setting: a function whose name says
/// only what is read returns an error, and the one with `_or` and the replacement in its name
/// uses that, with a warning.
pub enum EnvReader {
    /// The variables of this process. Each is read when it is asked for, and no other is
    /// touched: some hold secrets that are none of the setting's business.
    Process,
    /// Only these variables, so that a test need not change those of the process.
    Given(HashMap<String, OsString>),
}

impl EnvReader {
    /// The text of the variable `name` as written.
    pub fn text(&self, name: &str) -> Result<Option<String>> {
        self.variable(name)
            .map(|value| Self::utf8(name, value))
            .transpose()
    }

    /// [`Self::text`], or `None` when it is not UTF-8.
    pub fn text_or_none(&self, name: &str) -> Option<String> {
        Self::or_none(self.text(name))
    }

    /// The text of the variable `name` as written, for a setting where an empty text does not mean
    /// the same as none.
    pub fn raw_text(&self, name: &str) -> Result<Option<String>> {
        self.raw_variable(name)
            .map(|value| Self::utf8(name, value))
            .transpose()
    }

    /// [`Self::raw_text`], or `None` when it is not UTF-8.
    pub fn raw_text_or_none(&self, name: &str) -> Option<String> {
        Self::or_none(self.raw_text(name))
    }

    /// The path in the variable `name` as written. It need not be UTF-8.
    pub fn path(&self, name: &str) -> Option<PathBuf> {
        self.variable(name).map(PathBuf::from)
    }

    /// The value of the variable `name`, an error when it cannot be read.
    pub fn value<T>(&self, name: &str) -> Result<Option<T>>
    where
        T: FromStr,
        T::Err: Display,
    {
        self.trimmed(name)?
            .map(|value| {
                value
                    .parse()
                    .map_err(|e| anyhow!("{name}={value:?} is invalid: {e}"))
            })
            .transpose()
    }

    /// The value of the variable `name`, or `default` when it is not set or cannot be read.
    pub fn value_or<T>(&self, name: &str, default: T) -> T
    where
        T: FromStr + Display,
        T::Err: Display,
    {
        Self::or_default(self.value(name), default)
    }

    /// The value of the variable `name`, or `None` when it is not set or cannot be read.
    pub fn value_or_none<T>(&self, name: &str) -> Option<T>
    where
        T: FromStr,
        T::Err: Display,
    {
        Self::or_none(self.value(name))
    }

    /// The value of the variable `name`, brought into `range`, whose default it is when not set.
    /// An error when it cannot be read.
    pub fn value_in<T>(&self, name: &str, range: &SettingRange<T>) -> Result<T>
    where
        T: FromStr + Copy + Display + PartialOrd,
        T::Err: Display,
    {
        Ok(self.value(name)?.map_or(range.default_value(), |value| {
            range.check(value).unwrap_or_else(|outside| {
                tracing::warn!("{name}={outside}");
                outside.replacement
            })
        }))
    }

    /// The value of the variable `name`, brought into `range`, whose default it is when not set or
    /// not readable.
    pub fn value_in_or_default<T>(&self, name: &str, range: &SettingRange<T>) -> T
    where
        T: FromStr + Copy + Display + PartialOrd,
        T::Err: Display,
    {
        Self::or_default(self.value_in(name, range).map(Some), range.default_value())
    }

    /// The seconds in the variable `name`, brought into `range`, whose default they are when not
    /// set. An error when they are not a whole number.
    pub fn seconds(&self, name: &str, range: &SettingRange<u64>) -> Result<Duration> {
        self.value_in(name, range).map(Duration::from_secs)
    }

    /// The seconds in the variable `name`, brought into `range`, whose default they are when not
    /// set or not a whole number.
    pub fn seconds_or_default(&self, name: &str, range: &SettingRange<u64>) -> Duration {
        Duration::from_secs(self.value_in_or_default(name, range))
    }

    /// Whether the variable `name` switches something on or off, an error when it says neither.
    pub fn switch(&self, name: &str) -> Result<Option<bool>> {
        self.trimmed(name)?
            .map(|value| match value.to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(true),
                "false" | "0" => Ok(false),
                _ => Err(anyhow!("{name}={value:?} is not true, false, 1 or 0")),
            })
            .transpose()
    }

    /// Whether the variable `name` switches something on or off, or `default` when it is not set
    /// or says neither.
    pub fn switch_or(&self, name: &str, default: bool) -> bool {
        Self::or_default(self.switch(name), default)
    }

    fn variable(&self, name: &str) -> Option<OsString> {
        self.raw_variable(name).filter(|value| !value.is_empty())
    }

    fn raw_variable(&self, name: &str) -> Option<OsString> {
        match self {
            Self::Process => std::env::var_os(name),
            Self::Given(variables) => variables.get(name).cloned(),
        }
    }

    fn utf8(name: &str, value: OsString) -> Result<String> {
        value
            .into_string()
            // Without the value, which may be a secret.
            .map_err(|_| anyhow!("{name} is not valid UTF-8"))
    }

    fn trimmed(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .text(name)?
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()))
    }

    fn or_default<T: Display>(read: Result<Option<T>>, default: T) -> T {
        read.unwrap_or_else(|e| {
            tracing::warn!("{e}; using {default}");
            None
        })
        .unwrap_or(default)
    }

    fn or_none<T>(read: Result<Option<T>>) -> Option<T> {
        read.unwrap_or_else(|e| {
            tracing::warn!("{e}; ignoring it");
            None
        })
    }
}

impl<K: Into<String>, V: Into<OsString>> FromIterator<(K, V)> for EnvReader {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(variables: I) -> Self {
        Self::Given(
            variables
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANGE: SettingRange<u64> = SettingRange::new(1..=600, 10);

    /// A reader of the one variable `NAME`.
    fn env(value: impl Into<OsString>) -> EnvReader {
        EnvReader::from_iter([("NAME", value)])
    }

    fn unset() -> EnvReader {
        EnvReader::from_iter::<[(&str, &str); 0]>([])
    }

    #[cfg(unix)]
    fn not_utf8() -> EnvReader {
        use std::os::unix::ffi::OsStringExt;
        env(OsString::from_vec(b"secret\xff".to_vec()))
    }

    #[test]
    fn the_variables_of_the_process_are_read() {
        let env = EnvReader::Process;
        assert_eq!(
            env.text("CARGO_MANIFEST_DIR").unwrap(),
            std::env::var("CARGO_MANIFEST_DIR").ok()
        );
    }

    #[test]
    fn a_text_and_a_path_are_read_as_written() {
        assert_eq!(env(" a b ").text("NAME").unwrap().unwrap(), " a b ");
        assert_eq!(env(" a b ").text_or_none("NAME").unwrap(), " a b ");
        assert_eq!(env(" a b ").path("NAME").unwrap(), PathBuf::from(" a b "));
    }

    #[test]
    fn a_raw_text_may_be_empty() {
        assert_eq!(unset().raw_text("NAME").unwrap(), None);
        assert_eq!(unset().raw_text_or_none("NAME"), None);
        for value in ["", " ", " a b "] {
            let env = env(value);
            assert_eq!(env.raw_text("NAME").unwrap().as_deref(), Some(value));
            assert_eq!(env.raw_text_or_none("NAME").as_deref(), Some(value));
        }
    }

    #[test]
    fn a_number_is_read_without_the_spaces_around_it() {
        for value in ["5", " 5", "5\t"] {
            assert_eq!(env(value).value("NAME").unwrap(), Some(5u32), "{value:?}");
            assert_eq!(env(value).value_or("NAME", 7u32), 5, "{value:?}");
            assert_eq!(env(value).value_or_none("NAME"), Some(5u32), "{value:?}");
        }
    }

    #[test]
    fn an_empty_variable_is_not_set() {
        for env in [unset(), env("")] {
            assert_eq!(env.text("NAME").unwrap(), None);
            assert_eq!(env.text_or_none("NAME"), None);
            assert_eq!(env.path("NAME"), None);
        }
        for env in [unset(), env(""), env(" ")] {
            assert_eq!(env.value::<u32>("NAME").unwrap(), None);
            assert_eq!(env.value_or("NAME", 7u32), 7);
            assert_eq!(env.value_or_none::<u32>("NAME"), None);
            assert_eq!(env.value_in("NAME", &RANGE).unwrap(), 10);
            assert_eq!(env.value_in_or_default("NAME", &RANGE), 10);
            assert_eq!(env.seconds("NAME", &RANGE).unwrap().as_secs(), 10);
            assert_eq!(env.seconds_or_default("NAME", &RANGE).as_secs(), 10);
            assert_eq!(env.switch("NAME").unwrap(), None);
            assert!(env.switch_or("NAME", true));
        }
    }

    #[test]
    fn a_number_that_cannot_be_read_is_an_error_the_default_or_none() {
        for value in ["many", "-1", "1.5", "4294967296"] {
            let env = env(value);
            let error = env.value::<u32>("NAME").unwrap_err().to_string();
            assert!(error.contains("NAME") && error.contains(value), "{error}");
            assert_eq!(env.value_or("NAME", 7u32), 7, "{value}");
            assert_eq!(env.value_or_none::<u32>("NAME"), None, "{value}");
        }
        for value in ["soon", "-1", "1.5", "18446744073709551616"] {
            let env = env(value);
            for error in [
                env.value_in("NAME", &RANGE).unwrap_err(),
                env.seconds("NAME", &RANGE).unwrap_err(),
            ] {
                let error = error.to_string();
                assert!(error.contains("NAME") && error.contains(value), "{error}");
            }
            assert_eq!(env.value_in_or_default("NAME", &RANGE), 10, "{value}");
            assert_eq!(env.seconds_or_default("NAME", &RANGE).as_secs(), 10);
        }
    }

    #[test]
    fn a_number_is_brought_into_its_range() {
        for (value, expected) in [("1", 1), (" 5 ", 5), ("600", 600), ("601", 600), ("0", 10)] {
            let env = env(value);
            let seconds = Duration::from_secs(expected);
            assert_eq!(env.value_in("NAME", &RANGE).unwrap(), expected, "{value}");
            assert_eq!(env.value_in_or_default("NAME", &RANGE), expected, "{value}");
            assert_eq!(env.seconds("NAME", &RANGE).unwrap(), seconds, "{value}");
            assert_eq!(env.seconds_or_default("NAME", &RANGE), seconds, "{value}");
        }
    }

    #[test]
    fn a_switch_is_true_false_one_or_zero_in_any_case() {
        for (value, expected) in [
            ("true", true),
            ("TRUE", true),
            (" true ", true),
            ("1", true),
            ("false", false),
            ("False", false),
            ("0", false),
        ] {
            assert_eq!(
                env(value).switch("NAME").unwrap(),
                Some(expected),
                "{value}"
            );
            assert_eq!(env(value).switch_or("NAME", !expected), expected, "{value}");
        }
    }

    #[test]
    fn an_unknown_switch_is_an_error_or_the_default() {
        for value in ["yes", "on", "2", "true,false"] {
            let error = env(value).switch("NAME").unwrap_err().to_string();
            assert!(error.contains("NAME") && error.contains(value), "{error}");
            assert!(env(value).switch_or("NAME", true), "{value}");
            assert!(!env(value).switch_or("NAME", false), "{value}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_value_that_is_not_utf8_is_not_shown_in_the_error() {
        let env = not_utf8();
        for error in [
            env.text("NAME").unwrap_err(),
            env.raw_text("NAME").unwrap_err(),
            env.value::<u32>("NAME").unwrap_err(),
            env.value_in("NAME", &RANGE).unwrap_err(),
            env.seconds("NAME", &RANGE).unwrap_err(),
            env.switch("NAME").unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "NAME is not valid UTF-8");
        }
        assert_eq!(env.text_or_none("NAME"), None);
        assert_eq!(env.raw_text_or_none("NAME"), None);
        assert_eq!(env.value_or("NAME", 7u32), 7);
        assert_eq!(env.value_or_none::<u32>("NAME"), None);
        assert_eq!(env.value_in_or_default("NAME", &RANGE), 10);
        assert_eq!(env.seconds_or_default("NAME", &RANGE).as_secs(), 10);
        assert!(env.switch_or("NAME", true));
    }

    #[cfg(unix)]
    #[test]
    fn a_path_need_not_be_utf8() {
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(
            not_utf8().path("NAME").unwrap().as_os_str().as_bytes(),
            b"secret\xff"
        );
    }
}
