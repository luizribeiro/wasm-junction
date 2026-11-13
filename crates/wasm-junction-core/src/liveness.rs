use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether an invocation, and every invocation that encloses it, is still wanted by its caller.
///
/// A token is cancelled when the caller drops the call it belongs to. A child token, made for a
/// nested call, reads as cancelled as soon as any of its ancestors is. Cancelling never runs code
/// and needs no executor: work checks the token before it starts.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct Liveness(Arc<LivenessNode>);

#[derive(Default)]
struct LivenessNode {
    cancelled: AtomicBool,
    parent: Option<Liveness>,
}

impl Liveness {
    /// Returns a child token: cancelling this token cancels the child, while cancelling the
    /// child leaves this token alive.
    #[must_use]
    pub fn child(&self) -> Self {
        Self(Arc::new(LivenessNode {
            cancelled: AtomicBool::new(false),
            parent: Some(self.clone()),
        }))
    }

    /// Cancels this token and every token descended from it.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
    }

    /// Returns whether this token or any of its ancestors was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        let mut node = Some(self);
        while let Some(Self(current)) = node {
            if current.cancelled.load(Ordering::Acquire) {
                return true;
            }
            node = current.parent.as_ref();
        }
        false
    }
}

impl fmt::Debug for Liveness {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Liveness")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::Liveness;

    #[test]
    fn cancelling_a_parent_cancels_every_descendant() {
        let summary = Liveness::default();
        let translation = summary.child();
        let glossary = translation.child();

        summary.cancel();

        assert!(translation.is_cancelled());
        assert!(glossary.is_cancelled());
    }

    #[test]
    fn cancelling_a_child_leaves_its_parent_and_siblings_alive() {
        let summary = Liveness::default();
        let translation = summary.child();
        let glossary = summary.child();

        translation.cancel();

        assert!(translation.is_cancelled());
        assert!(!summary.is_cancelled());
        assert!(!glossary.is_cancelled());
    }

    #[test]
    fn clones_share_one_token() {
        let summary = Liveness::default();
        let held = summary.clone();

        held.cancel();

        assert!(summary.is_cancelled());
    }
}
