use semver::Version;

/// Returns whether two versioned WIT interface names are semver-compatible.
///
/// Exact versions always match. Stable major versions are compatible, while pre-1.0 interfaces
/// require the same nonzero minor version. Prerelease versions only match exactly.
#[must_use]
pub fn interfaces_compatible(requested: &str, provided: &str) -> bool {
    if requested == provided {
        return true;
    }
    let (Some((requested_name, requested_version)), Some((provided_name, provided_version))) =
        (requested.rsplit_once('@'), provided.rsplit_once('@'))
    else {
        return false;
    };
    if requested_name != provided_name {
        return false;
    }
    let (Ok(requested), Ok(provided)) = (
        Version::parse(requested_version),
        Version::parse(provided_version),
    ) else {
        return false;
    };
    if requested.major == provided.major
        && requested.minor == provided.minor
        && requested.patch == provided.patch
        && requested.pre == provided.pre
    {
        return true;
    }
    if !requested.pre.is_empty() || !provided.pre.is_empty() {
        return false;
    }
    requested.major == provided.major
        && if requested.major == 0 {
            requested.minor != 0 && requested.minor == provided.minor
        } else {
            true
        }
}

#[cfg(test)]
mod tests {
    use super::interfaces_compatible;

    #[test]
    fn follows_wit_semver_tracks() {
        for (left, right) in [
            ("example:notes/api@1.0.0", "example:notes/api@1.2.3"),
            ("example:notes/api@0.2.0", "example:notes/api@0.2.9"),
        ] {
            assert!(interfaces_compatible(left, right));
            assert!(interfaces_compatible(right, left));
        }
        for (left, right) in [
            ("example:notes/api@0.1.0", "example:notes/api@0.2.0"),
            ("example:notes/api@1.0.0", "example:other/api@1.0.0"),
            ("example:notes/api@1.0.0-a", "example:notes/api@1.0.0-b"),
        ] {
            assert!(!interfaces_compatible(left, right));
        }
    }
}
