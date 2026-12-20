//! Safe, local calculator and unit conversion provider.

use std::time::{Duration, Instant};

const MAX_EXPRESSION_BYTES: usize = 512;
const EVALUATION_BUDGET: Duration = Duration::from_millis(25);

struct Deadline(Instant);

impl fend_core::Interrupt for Deadline {
    fn should_interrupt(&self) -> bool {
        Instant::now() >= self.0
    }
}

/// Evaluates an explicitly requested calculator expression.
///
/// The `=` prefix is mandatory so arbitrary search text can never be treated
/// as executable input. A fresh context prevents assignments from leaking
/// between queries, and preview evaluation disables random functions and
/// filters multiline or unbounded output.
#[must_use]
pub fn evaluate(query: &str) -> Option<String> {
    let expression = query.trim().strip_prefix('=')?.trim();
    if expression.is_empty() || expression.len() > MAX_EXPRESSION_BYTES {
        return None;
    }
    let context = fend_core::Context::new();
    let deadline = Deadline(Instant::now() + EVALUATION_BUDGET);
    let result = fend_core::evaluate_preview_with_interrupt(expression, &context, &deadline);
    let output = result.get_main_result().trim();
    (!output.is_empty()).then(|| output.to_owned())
}

#[cfg(test)]
mod tests {
    use super::evaluate;

    #[test]
    fn requires_an_explicit_calculator_prefix() {
        assert_eq!(evaluate("1 + 1"), None);
        assert_eq!(evaluate("= 1 + 1").as_deref(), Some("2"));
    }

    #[test]
    fn converts_units_without_network_access() {
        let result = evaluate("= 5 km to m").unwrap();
        assert!(result.starts_with("5000"));
    }

    #[test]
    fn rejects_empty_and_unbounded_input() {
        assert_eq!(evaluate("="), None);
        assert_eq!(evaluate(&format!("= {}", "1".repeat(513))), None);
    }
}
