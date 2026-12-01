use semver::{BuildMetadata, Version};

/// Returns whether two versioned WIT interface names are semver-compatible.
///
/// Exact versions always match. Stable major versions are compatible, while pre-1.0 interfaces
/// require the same nonzero minor version. Prerelease versions only match exactly.
#[must_use]
pub fn interfaces_compatible(requested: &str, provided: &str) -> bool {
    requested == provided
        || InterfaceTrack::of(requested).key(requested)
            == InterfaceTrack::of(provided).key(provided)
}

/// Where a versioned interface name sits among its compatible versions.
///
/// It is parsed once from a name, so a value that keeps the name can compare by track without
/// parsing the name again.
#[derive(Clone, Debug)]
pub(crate) struct InterfaceTrack {
    /// The length of the prefix that compatible names share: the name without its version, or
    /// the whole name when only an exact match will do.
    shared_len: usize,
    version: TrackVersion,
}

/// The part of a version that all of its compatible versions share.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TrackVersion {
    /// An unversioned name, or one whose version is not semver, which matches only itself.
    Exact,
    /// A stable major version.
    Major(u64),
    /// A pre-1.0 version with a nonzero minor.
    Minor(u64),
    /// A `0.0.x` or prerelease version, which matches only itself.
    Pinned(Version),
}

impl InterfaceTrack {
    pub(crate) fn of(interface: &str) -> Self {
        let exact = Self {
            shared_len: interface.len(),
            version: TrackVersion::Exact,
        };
        let Some((name, version)) = interface.rsplit_once('@') else {
            return exact;
        };
        let Ok(version) = Version::parse(version) else {
            return exact;
        };
        let version = if !version.pre.is_empty() || version.major == 0 && version.minor == 0 {
            TrackVersion::Pinned(Version {
                build: BuildMetadata::EMPTY,
                ..version
            })
        } else if version.major == 0 {
            TrackVersion::Minor(version.minor)
        } else {
            TrackVersion::Major(version.major)
        };
        Self {
            shared_len: name.len(),
            version,
        }
    }

    /// Returns what every name on this track shares, given the name the track was parsed from.
    pub(crate) fn key<'a>(&'a self, interface: &'a str) -> (&'a str, &'a TrackVersion) {
        (
            interface.get(..self.shared_len).unwrap_or(interface),
            &self.version,
        )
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
            ("example:notes/api@0.0.1+old", "example:notes/api@0.0.1+new"),
        ] {
            assert!(interfaces_compatible(left, right));
            assert!(interfaces_compatible(right, left));
        }
        for (left, right) in [
            ("example:notes/api@0.1.0", "example:notes/api@0.2.0"),
            ("example:notes/api@0.0.1", "example:notes/api@0.0.2"),
            ("example:notes/api@1.0.0", "example:other/api@1.0.0"),
            ("example:notes/api@1.0.0-a", "example:notes/api@1.0.0-b"),
            ("example:notes/api@1.0.0", "example:notes/api@1.0.0-a"),
            ("example:notes/api@1", "example:notes/api@1.2.0"),
            ("example:notes/api", "example:notes/api@1.0.0"),
        ] {
            assert!(!interfaces_compatible(left, right));
            assert!(!interfaces_compatible(right, left));
        }
    }

    #[test]
    fn every_name_is_compatible_with_itself() {
        for name in [
            "example:notes/api",
            "example:notes/api@1.0.0",
            "example:notes/api@0.0.1+build",
            "example:notes/api@1.0.0-rc.1",
            "example:notes/api@not-a-version",
        ] {
            assert!(interfaces_compatible(name, name), "{name}");
        }
    }
}
