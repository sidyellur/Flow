use crate::Patch;

pub const MAX_PATH_DEPTH: usize = 128;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_COMPONENT_BYTES: usize = 255;

/// A repository, workspace or branch identifier is one URL-safe segment.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 64
        || name.starts_with(['.', '-'])
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("use 1–64 ASCII letters, digits, dots, underscores or hyphens, starting with a letter, digit or underscore".into());
    }
    Ok(())
}

/// Reject ambiguous spellings instead of silently normalizing untrusted paths.
/// Callers materializing files on disk must also check for symlinks and aliases
/// specific to the target filesystem.
pub fn validate_path(path: &str) -> Result<(), String> {
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("path exceeds {MAX_PATH_BYTES} bytes"));
    }
    for (index, part) in path.split('/').enumerate() {
        if index >= MAX_PATH_DEPTH {
            return Err(format!("path exceeds {MAX_PATH_DEPTH} components"));
        }
        if part.is_empty() || part == "." || part == ".." {
            return Err("use a relative file path without empty, '.' or '..' components".into());
        }
        if part.len() > MAX_COMPONENT_BYTES {
            return Err(format!(
                "path component exceeds {MAX_COMPONENT_BYTES} bytes"
            ));
        }
        if part.ends_with([' ', '.'])
            || part.contains(['\\', ':', '"', '<', '>', '|', '?', '*'])
            || part.chars().any(char::is_control)
        {
            return Err("invalid character or trailing space or dot in path".into());
        }
        if part.eq_ignore_ascii_case(".flow")
            || part.eq_ignore_ascii_case(".git")
            || is_device(part)
        {
            return Err(format!("reserved path component: {part}"));
        }
    }
    Ok(())
}

// Windows interprets these as devices, even with an extension.
fn is_device(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or("").trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
    {
        return true;
    }
    stem.get(..3).is_some_and(|prefix| {
        (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
            && matches!(
                &stem[3..],
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
    })
}

/// Policy applies to writes *and* removals. Only full path segments match.
pub fn validate_policy(patch: &Patch, blocked_paths: &[String]) -> Result<(), String> {
    for blocked in blocked_paths {
        let blocked = blocked.strip_suffix('/').unwrap_or(blocked);
        validate_path(blocked)?;
        // Descendants sort together. A single range lookup avoids rescanning
        // large batches of paths for each policy rule.
        let prefix = format!("{blocked}/");
        let blocked_change = patch.get_key_value(blocked).or_else(|| {
            patch
                .range(prefix.clone()..)
                .next()
                .filter(|(path, _)| path.starts_with(&prefix))
        });
        if let Some((path, _)) = blocked_change {
            return Err(format!(
                "changes to {path} are blocked by policy ({blocked})"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_single_url_segments() {
        for good in ["alpha", "X_09.a-1", "_", &"a".repeat(64)] {
            validate_name(good).unwrap();
        }
        for bad in [
            "",
            "a/b",
            "..",
            ".local",
            "-arg",
            "a?b",
            "bad name",
            "ü",
            &"a".repeat(65),
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn paths_cannot_escape_or_alias_metadata() {
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "./test",
            "a/.",
            "a//file",
            "a/",
            ".flow",
            "a/.FLOW/config",
            ".Git/hooks/post-checkout",
            "dir/file\n",
            "a\0b",
            "C:/x",
            "a\\b",
            "docs/name.",
            "dir. /x",
            "nul.txt",
            "Con .txt",
            "com1",
            "lpt²",
            "readme:stream",
        ] {
            assert!(validate_path(path).is_err(), "{path:?}");
        }
        for path in [
            ".github/ci.yml",
            ".flowing",
            "docs/a b",
            "readme",
            "á漢字/📂",
            "com10",
        ] {
            validate_path(path).unwrap();
        }
    }

    #[test]
    fn path_length_limits_are_bytes_and_inclusive() {
        validate_path(&["a"; MAX_PATH_DEPTH].join("/")).unwrap();
        assert!(validate_path(&["a"; MAX_PATH_DEPTH + 1].join("/")).is_err());
        validate_path(&"a".repeat(MAX_COMPONENT_BYTES)).unwrap();
        assert!(validate_path(&"é".repeat(128)).is_err());
        let path = vec!["a".repeat(255); 16].join("/");
        assert!(validate_path(&format!("{path}/b")).is_err());
    }

    #[test]
    fn path_policy_checks_removals_at_directory_boundaries() {
        let rules = ["a/b".to_owned()];
        for file in ["a/b", "a/b/c", "a/b/c/d"] {
            let patch = Patch::from([(file.into(), None)]);
            assert!(validate_policy(&patch, &rules).is_err());
        }
        let patch = Patch::from([("a/bc".into(), Some("hash".into()))]);
        validate_policy(&patch, &rules).unwrap();
        assert!(validate_policy(&patch, &["a/".into()]).is_err());
        assert!(validate_policy(&patch, &["".into()]).is_err());
    }
}
