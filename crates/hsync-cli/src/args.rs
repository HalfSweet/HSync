//! Lightweight command-line argument parser supporting `--option value`, `--option=value`,
//! short aliases (`-o`, `-h`, `-v`), repeatable values, flags and positional arguments.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::str::FromStr;

use crate::error::CliError;

/// Global flags accepted before or after any subcommand.
pub const GLOBAL_FLAGS: &[&str] = &["json", "help", "version"];

/// Global value options accepted before or after any subcommand.
pub const GLOBAL_OPTIONS: &[&str] = &["firmware-dir", "demo-file"];

/// Parsed command-line arguments.
#[derive(Debug, Default, Clone)]
pub struct Args {
    positional: Vec<String>,
    options: BTreeMap<String, Vec<String>>,
    flags: Vec<String>,
}

impl Args {
    /// Parses `raw` arguments given the known `flags` (no value), `options` (one value each) and
    /// short option mappings (`('o', "out")`).
    pub fn parse(
        raw: impl IntoIterator<Item = String>,
        flags: &[&str],
        options: &[&str],
        shorts: &[(char, &str)],
    ) -> Result<Self, CliError> {
        let mut parsed = Self::default();
        let mut iter = raw.into_iter();
        let is_flag = |name: &str| flags.contains(&name) || GLOBAL_FLAGS.contains(&name);
        let is_option = |name: &str| options.contains(&name) || GLOBAL_OPTIONS.contains(&name);

        while let Some(arg) = iter.next() {
            if arg == "--" {
                parsed.positional.extend(iter.by_ref());
                break;
            }
            if let Some(rest) = arg.strip_prefix("--") {
                if rest.is_empty() {
                    continue;
                }
                if let Some((name, value)) = rest.split_once('=') {
                    if is_flag(name) {
                        return Err(CliError::usage(format!(
                            "flag --{name} does not take a value"
                        )));
                    }
                    if !is_option(name) {
                        return Err(CliError::usage(format!("unknown option --{name}")));
                    }
                    parsed
                        .options
                        .entry(name.to_owned())
                        .or_default()
                        .push(value.to_owned());
                } else if is_flag(rest) {
                    parsed.flags.push(rest.to_owned());
                } else if is_option(rest) {
                    let value = iter.next().ok_or_else(|| {
                        CliError::usage(format!("option --{rest} requires a value"))
                    })?;
                    parsed
                        .options
                        .entry(rest.to_owned())
                        .or_default()
                        .push(value);
                } else {
                    return Err(CliError::usage(format!("unknown option --{rest}")));
                }
                continue;
            }
            if arg.starts_with('-') && arg.len() >= 2 {
                if arg.len() == 2 {
                    let ch = arg.as_bytes()[1] as char;
                    if ch == 'h' {
                        parsed.flags.push("help".to_owned());
                        continue;
                    }
                    if ch == 'V' {
                        parsed.flags.push("version".to_owned());
                        continue;
                    }
                    if let Some(&(_, long)) = shorts.iter().find(|&&(short, _)| short == ch) {
                        if is_flag(long) {
                            parsed.flags.push(long.to_owned());
                        } else if is_option(long) {
                            let value = iter.next().ok_or_else(|| {
                                CliError::usage(format!("option -{ch} (--{long}) requires a value"))
                            })?;
                            parsed
                                .options
                                .entry(long.to_owned())
                                .or_default()
                                .push(value);
                        } else {
                            return Err(CliError::usage(format!("unknown option -{ch}")));
                        }
                        continue;
                    }
                }
                return Err(CliError::usage(format!(
                    "unknown option '{arg}' (use `--` before positional arguments starting with `-`)"
                )));
            }
            parsed.positional.push(arg);
        }

        Ok(parsed)
    }

    /// Positional arguments in order (excluding options and flags).
    pub fn positional(&self) -> &[String] {
        &self.positional
    }

    /// Whether flag `--name` was passed.
    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|flag| flag == name)
    }

    /// Last value supplied for `--name`.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.options
            .get(name)
            .and_then(|values| values.last())
            .map(String::as_str)
    }

    /// All values supplied for `--name`, in order.
    pub fn values(&self, name: &str) -> Vec<&str> {
        self.options
            .get(name)
            .map(|values| values.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Parses `--name` as `T`, returning `default` when absent.
    pub fn parsed<T: FromStr>(&self, name: &str, default: T) -> Result<T, CliError>
    where
        T::Err: Display,
    {
        match self.value(name) {
            None => Ok(default),
            Some(raw) => raw
                .parse()
                .map_err(|err| CliError::usage(format!("invalid --{name} '{raw}': {err}"))),
        }
    }

    /// Rejects any option or flag not listed in `known` or the global option set.
    pub fn only(&self, known: &[&str]) -> Result<(), CliError> {
        for name in self
            .options
            .keys()
            .map(String::as_str)
            .chain(self.flags.iter().map(String::as_str))
        {
            if !known.contains(&name)
                && !GLOBAL_FLAGS.contains(&name)
                && !GLOBAL_OPTIONS.contains(&name)
            {
                return Err(CliError::usage(format!("unknown option --{name}")));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_global_short_repeatable_and_positional_args() {
        let raw = [
            "capture",
            "--json",
            "-o",
            "out.hsync",
            "--decoder=i2c(scl=0,sda=1)",
            "--decoder",
            "uart(line=2)",
            "--instant",
        ]
        .into_iter()
        .map(str::to_owned);
        let args =
            Args::parse(raw, &["instant"], &["out", "decoder"], &[('o', "out")]).expect("parses");
        assert_eq!(args.positional(), &["capture"]);
        assert!(args.flag("json"));
        assert!(args.flag("instant"));
        assert_eq!(args.value("out"), Some("out.hsync"));
        assert_eq!(
            args.values("decoder"),
            vec!["i2c(scl=0,sda=1)", "uart(line=2)"]
        );
        assert!(args.only(&["out", "decoder", "instant"]).is_ok());
        assert!(args.only(&["out"]).is_err());

        // Unknown long or short flags must fail immediately instead of swallowing the next arg.
        let bogus = ["--bogus", "capture"].into_iter().map(str::to_owned);
        assert!(Args::parse(bogus, &[], &[], &[]).is_err());
        let bad_short = ["-x", "file.hsync"].into_iter().map(str::to_owned);
        assert!(Args::parse(bad_short, &[], &[], &[]).is_err());
    }
}
