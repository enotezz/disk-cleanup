use std::ffi::OsString;
use std::path::PathBuf;

use clap::Parser;

use crate::exclude::{parse_exclude, Exclude};

#[derive(Parser, Debug)]
#[command(name = "disk-cleanup")]
struct Cli {
    #[arg(short, long)]
    root: Vec<PathBuf>,
    #[arg(short, long)]
    exclude: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    pub roots: Vec<PathBuf>,
    pub excludes: Vec<Exclude>,
}

impl Args {
    pub fn try_parse_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let cli = Cli::try_parse_from(itr)?;
        for value in &cli.exclude {
            if value.is_empty() {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::InvalidValue,
                    "exclude must not be empty\n",
                ));
            }
        }
        let mut excludes = vec![parse_exclude("secrets").expect("default exclude")];
        for value in &cli.exclude {
            let rule = parse_exclude(value).map_err(|()| {
                clap::Error::raw(clap::error::ErrorKind::InvalidValue, "exclude is invalid\n")
            })?;
            excludes.push(rule);
        }
        let roots = if cli.root.is_empty() {
            let home = std::env::var_os("HOME").ok_or_else(|| {
                clap::Error::raw(
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "HOME is not set\n",
                )
            })?;
            vec![PathBuf::from(home)]
        } else {
            cli.root
        };
        Ok(Args { roots, excludes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exclude::parse_exclude;
    use std::path::PathBuf;
    use std::sync::Mutex;

    static HOME_LOCK: Mutex<()> = Mutex::new(());

    fn with_home<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _guard = HOME_LOCK.lock().unwrap();
        let old = std::env::var_os("HOME");
        match value {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        let out = f();
        match old {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        out
    }

    #[test]
    fn defaults_home_and_secrets_and_flags_append() {
        with_home(Some("/Users/repin"), || {
            let args = Args::try_parse_from(["disk-cleanup"]).unwrap();
            assert_eq!(args.roots, vec![PathBuf::from("/Users/repin")]);
            assert_eq!(args.excludes, vec![parse_exclude("secrets").unwrap()]);
        });

        let args = Args::try_parse_from([
            "disk-cleanup",
            "--root",
            "/work/a",
            "-r",
            "/work/b",
            "--exclude",
            "keep/out",
            "-e",
            "/tmp/skip",
        ])
        .unwrap();
        assert_eq!(
            args.roots,
            vec![PathBuf::from("/work/a"), PathBuf::from("/work/b")]
        );
        assert_eq!(
            args.excludes,
            vec![
                parse_exclude("secrets").unwrap(),
                parse_exclude("keep/out").unwrap(),
                parse_exclude("/tmp/skip").unwrap(),
            ]
        );
    }

    #[test]
    fn missing_home_is_an_error() {
        with_home(None, || {
            let err = Args::try_parse_from(["disk-cleanup"]).unwrap_err();
            assert!(err.to_string().contains("HOME"));
        });
    }

    #[test]
    fn empty_exclude_is_an_error() {
        let err = Args::try_parse_from(["disk-cleanup", "--root", "/work", "-e", ""]).unwrap_err();
        assert!(err.to_string().contains("exclude"));
    }
}
