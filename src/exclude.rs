use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exclude {
    Name(OsString),
    Path(PathBuf),
}

pub fn parse_exclude(value: &str) -> Result<Exclude, ()> {
    if value.is_empty() {
        return Err(());
    }
    if value.contains(std::path::MAIN_SEPARATOR) || Path::new(value).is_absolute() {
        Ok(Exclude::Path(PathBuf::from(value)))
    } else {
        Ok(Exclude::Name(OsString::from(value)))
    }
}

pub fn directory_excluded(path: &Path, roots: &[PathBuf], rules: &[Exclude]) -> bool {
    rules.iter().any(|rule| match rule {
        Exclude::Name(name) => path.file_name().is_some_and(|got| got == name),
        Exclude::Path(rule_path) => {
            if rule_path.is_absolute() {
                path == rule_path
            } else {
                roots.iter().any(|root| path == root.join(rule_path))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn name_matches_any_depth_and_path_matches_once() {
        let roots = [PathBuf::from("/work")];
        let rules = vec![
            parse_exclude("secrets").unwrap(),
            parse_exclude("keep/out").unwrap(),
            parse_exclude("/work/only").unwrap(),
        ];
        assert!(directory_excluded(Path::new("/work/proj/secrets"), &roots, &rules));
        assert!(directory_excluded(Path::new("/work/keep/out"), &roots, &rules));
        assert!(!directory_excluded(Path::new("/other/keep/out"), &roots, &rules));
        assert!(directory_excluded(Path::new("/work/only"), &roots, &rules));
        assert!(!directory_excluded(Path::new("/work/also/only"), &roots, &rules));
        assert!(parse_exclude("").is_err());
    }
}
