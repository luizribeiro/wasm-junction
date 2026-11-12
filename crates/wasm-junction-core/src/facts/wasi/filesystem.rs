/// Guest-visible paths for descriptor arguments on filesystem calls.
///
/// Preview 2 and Preview 3 descriptor methods carry this fact. Paths are ordered like the
/// descriptor arguments, with a method receiver first.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Preopen {
    /// Guest-visible paths for the call's descriptor arguments.
    pub guest_paths: Vec<String>,
}

impl Preopen {
    /// Creates the filesystem fact for guest-visible descriptor paths.
    #[must_use]
    pub const fn new(guest_paths: Vec<String>) -> Self {
        Self { guest_paths }
    }
}
