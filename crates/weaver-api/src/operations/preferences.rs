//! Per-operator preferences: fixed-key personal UI overrides (terminal
//! theme/font/size and session-list filters/sort layered over inherited
//! defaults) plus free-form personal agent instructions (`instructions.*`).
//!
//! Distinct from `settings.*`: those are server-wide runtime configuration
//! with an admin-gated write (`settings.patch` is `actor = Admin`). This is
//! read/write by any signed-in human about their own account only.

use super::registry::OperationSpec;
use super::OperationBundle;

pub(super) use super::prelude;
pub mod get {
    use super::prelude::*;

    /// Get this operator's personal UI preference overrides (terminal theme,
    /// font, font size, and the session-list filter/sort selections), each
    /// layered over its effective inherited value.
    #[operation(id = "preferences.get", actor = User, scope = Global, risk = Read)]
    pub struct Input {}

    pub type Output = UserPreferencesEnvelope;
}

pub mod patch {
    use super::prelude::*;
    use serde_json::Value;
    use std::collections::BTreeMap;

    /// Set or clear this operator's personal UI preferences.
    ///
    /// `changes` is `key -> value`, where the value is any JSON scalar a caller
    /// would naturally write (`"dark"`, `13`, `null`); the server reduces it to
    /// the string the row stores. A `null` value clears the key back to the value
    /// it inherits. Unknown keys are rejected per key with the whole patch
    /// refused, so a typo cannot half apply.
    #[operation(id = "preferences.patch", actor = User, scope = Global, risk = Write)]
    pub struct Input {
        #[operand(json, default = BTreeMap::new())]
        pub changes: BTreeMap<String, Option<Value>>,
    }

    pub type Output = UserPreferencesEnvelope;
}

pub mod instructions {
    //! A user's personal agent instructions — plain markdown injected into
    //! their interactive sessions at start, handoff, and after compaction.
    //! Kept apart from the scalar UI preferences above: it is served by its
    //! own operations and never appears in the patch allowlist.

    pub(super) use super::prelude;

    pub mod get {
        use super::prelude::*;

        /// Get this operator's personal agent instructions, or empty text
        /// when none are set. Rendered as the plain markdown so piping stays
        /// clean.
        #[operation(id = "preferences.instructions.get", actor = User, scope = Global,
                    risk = Read, cli = "preferences instructions get", render = custom)]
        pub struct Input {}

        pub type Output = UserInstructionsView;
    }

    pub mod set {
        use super::prelude::*;

        /// Set this operator's personal agent instructions, replacing any
        /// previous value. Empty (or all-whitespace) markdown clears them.
        /// At most 64 KiB is accepted.
        #[operation(id = "preferences.instructions.set", actor = User, scope = Global,
                    risk = Write, cli = "preferences instructions set")]
        pub struct Input {
            /// The full markdown to store.
            pub instructions: String,
        }

        pub type Output = UserInstructionsView;
    }
}

static OPERATIONS: &[&OperationSpec] = &[
    get::SPEC,
    patch::SPEC,
    instructions::get::SPEC,
    instructions::set::SPEC,
];

pub(super) const fn bundle() -> OperationBundle {
    OperationBundle {
        name: "preferences",
        label: "Operator preferences",
        operations: OPERATIONS,
    }
}
