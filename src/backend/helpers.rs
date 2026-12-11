//! Backend helper tests. The `syntax_diagnostics` conversion this module
//! used to host moved down to `crate::features::diagnostics` (features is
//! the lower layer; the layering ratchet forbids features -> backend).

#[cfg(test)]
#[path = "helpers_tests.rs"]
mod tests;
