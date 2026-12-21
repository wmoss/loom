//! Text rendering for personal agent instructions.

use crate::dto::UserInstructionsView;
use crate::operations::preferences;
use crate::operations::{NoView, Render};

impl Render for preferences::instructions::get::Op {
    // The markdown alone, so `loom preferences instructions get` pipes into a
    // file or another command without JSON wrapping.
    fn text(output: &UserInstructionsView, _: &NoView) -> String {
        output.instructions.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_instructions_verbatim_without_wrapping() {
        let view = UserInstructionsView {
            instructions: "# Style\n- Keep commits concise.".to_string(),
            updated_at: Some("2026-12-20T00:00:00Z".to_string()),
            max_bytes: 65_536,
        };
        assert_eq!(
            preferences::instructions::get::Op::text(&view, &NoView),
            "# Style\n- Keep commits concise."
        );

        let empty = UserInstructionsView {
            instructions: String::new(),
            updated_at: None,
            max_bytes: 65_536,
        };
        assert_eq!(
            preferences::instructions::get::Op::text(&empty, &NoView),
            ""
        );
    }
}
