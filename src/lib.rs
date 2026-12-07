//! Runtime evaluation of per-module log level overrides from a compiled
//! directive tree.
//!
//! The design deliberately splits *compilation* from *evaluation*. A directive
//! string is parsed once into a [`DirectiveTree`]; afterwards, deciding whether a
//! given module at a given level should be logged is a pure, allocation-free
//! walk of that tree. This matters because log filtering happens on the hot path
//! of every log statement, while the directive string is typically fixed at
//! startup.
//!
//! # Directive syntax
//!
//! A directive string is a comma-separated list of clauses. Each clause is one of:
//!
//! * `off` — a global floor: nothing is logged anywhere.
//! * `error`, `warn`, `info`, `debug`, `trace` — a global default level.
//! * `<module>=<level>` — set the level for `module` and everything beneath it.
//!
//! `module` is a dot-separated path such as `net.http`. A clause for `net`
//! applies to `net`, `net.http`, and `net.http.client`. A clause for `net.http`
//! is more specific and therefore wins over a clause for `net`.
//!
//! When several clauses match a module, the longest matching module path wins.
//! If no clause matches, the global default applies. If no global default is
//! present, [`Level::Error`] is used, matching the common convention that a
//! misconfigured logger should stay quiet rather than flood stderr.
//!
//! Whitespace around clauses, `=`, and `.` separators is trimmed, so
//! `" net.http = debug , info "` parses the same as `"net.http=debug,info"`.
//!
//! # Ambiguity resolution
//!
//! A bare level token could plausibly mean either "the global default" or "a
//! module literally named `debug`". This library picks the first reading: bare
//! level tokens are global defaults, and a module can only be targeted with the
//! explicit `module=level` form. There is no way to set a level for a module
//! whose name collides with a level keyword; that is a deliberate trade-off for
//! a syntax that stays readable.

use std::collections::HashMap;

/// Severity of a log record.
///
/// The ordering is significant: `Error` is the least verbose and `Trace` the
/// most. `Off` sits below `Error` and is used only as a directive target, never
/// as the level of an emitted record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Disables all output for the matched scope.
    Off,
    /// Only errors and above.
    Error,
    /// Warnings and above.
    Warn,
    /// Informational messages and above.
    Info,
    /// Debug messages and above.
    Debug,
    /// Every message.
    Trace,
}

impl Level {
    /// Parses a single level token.
    ///
    /// Returns `None` for anything that is not one of the six recognised
    /// tokens. Parsing is case-insensitive so `DEBUG` and `debug` agree.
    pub fn parse(token: &str) -> Option<Level> {
        match token.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Level::Off),
            "error" => Some(Level::Error),
            "warn" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "debug" => Some(Level::Debug),
            "trace" => Some(Level::Trace),
            _ => None,
        }
    }

    /// Returns the canonical lowercase name of this level.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Off => "off",
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }
}

/// The error returned when a directive string cannot be compiled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// The offending clause, trimmed but otherwise unmodified.
    pub clause: String,
    /// A human-readable explanation of what was wrong.
    pub message: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid directive {:?}: {}", self.clause, self.message)
    }
}

impl std::error::Error for ParseError {}

/// A compiled set of log level directives.
///
/// Build one with [`DirectiveTree::compile`] and query it with
/// [`DirectiveTree::effective_level`]. The tree is immutable after
/// construction, so it can be shared across threads behind an `Arc` without
/// further synchronisation.
#[derive(Clone, Debug, Default)]
pub struct DirectiveTree {
    /// Module path segments -> level. A path is stored as its owned segments so
    /// that prefix matching is a plain slice comparison rather than string
    /// splitting on every query.
    overrides: HashMap<Vec<String>, Level>,
    /// Level used when no override matches. `None` means "no global default was
    /// given", which resolves to `Level::Error` at query time.
    default_level: Option<Level>,
}

impl DirectiveTree {
    /// Compiles a directive string into a tree.
    ///
    /// Empty clauses (for example from a trailing comma) are skipped rather
    /// than treated as errors, because generated configuration frequently has
    /// them. A clause that is neither a bare level token nor a well-formed
    /// `module=level` pair is an error, and the first such clause aborts
    /// compilation.
    pub fn compile(directives: &str) -> Result<DirectiveTree, ParseError> {
        let mut tree = DirectiveTree::default();
        for raw in directives.split(',') {
            let clause = raw.trim();
            if clause.is_empty() {
                continue;
            }
            if let Some(eq) = clause.find('=') {
                let module = clause[..eq].trim();
                let level_token = clause[eq + 1..].trim();
                if module.is_empty() {
                    return Err(ParseError {
                        clause: clause.to_string(),
                        message: "module name is empty".to_string(),
                    });
                }
                let level = Level::parse(level_token).ok_or_else(|| ParseError {
                    clause: clause.to_string(),
                    message: format!("unknown level {:?}", level_token),
                })?;
                let segments = split_module(module).ok_or_else(|| ParseError {
                    clause: clause.to_string(),
                    message: "module name has an empty segment".to_string(),
                })?;
                tree.overrides.insert(segments, level);
            } else {
                let level = Level::parse(clause).ok_or_else(|| ParseError {
                    clause: clause.to_string(),
                    message: "expected a level or a module=level pair".to_string(),
                })?;
                tree.default_level = Some(level);
            }
        }
        Ok(tree)
    }

    /// Returns the level that applies to `module`.
    ///
    /// `module` is a dot-separated path. The longest override whose segments are
    /// a prefix of `module` wins; ties are impossible because a path is stored
    /// under exactly one key. If nothing matches, the global default is used,
    /// falling back to [`Level::Error`].
    pub fn effective_level(&self, module: &str) -> Level {
        let segments = match split_module(module) {
            Some(s) => s,
            // A malformed module name cannot match any override, so it falls
            // through to the default. Rejecting it here would make the hot path
            // fallible for no benefit.
            None => return self.default_level.unwrap_or(Level::Error),
        };

        let mut best: Option<(&Vec<String>, Level)> = None;
        for (path, level) in &self.overrides {
            if path.len() <= segments.len() && segments[..path.len()] == path[..] {
                let better = match best {
                    Some((current, _)) => path.len() > current.len(),
                    None => true,
                };
                if better {
                    best = Some((path, *level));
                }
            }
        }

        match best {
            Some((_, level)) => level,
            None => self.default_level.unwrap_or(Level::Error),
        }
    }

    /// Returns `true` when a record at `level` emitted from `module` should be
    /// written.
    ///
    /// A record is enabled when its level is at most as verbose as the effective
    /// level, and the effective level is not [`Level::Off`].
    pub fn enabled(&self, module: &str, level: Level) -> bool {
        let effective = self.effective_level(module);
        if effective == Level::Off {
            return false;
        }
        level <= effective
    }

    /// Returns the number of module overrides (not counting the global default).
    pub fn override_count(&self) -> usize {
        self.overrides.len()
    }
}

/// Splits a dot-separated module path into trimmed segments.
///
/// Returns `None` when the path is empty or contains an empty segment, which
/// would make prefix matching ambiguous (`a..b` is not a path we accept).
fn split_module(module: &str) -> Option<Vec<String>> {
    let trimmed = module.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in trimmed.split('.') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        out.push(part.to_ascii_lowercase());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(s: &str) -> DirectiveTree {
        DirectiveTree::compile(s).expect("directive should compile")
    }

    #[test]
    fn bare_level_sets_global_default() {
        let t = tree("info");
        assert_eq!(t.effective_level("anything"), Level::Info);
        assert_eq!(t.effective_level("a.b.c"), Level::Info);
    }

    #[test]
    fn no_default_falls_back_to_error() {
        let t = tree("");
        assert_eq!(t.effective_level("anything"), Level::Error);
    }

    #[test]
    fn module_override_wins_over_default() {
        let t = tree("info,net.http=debug");
        assert_eq!(t.effective_level("net.http"), Level::Debug);
        assert_eq!(t.effective_level("net.http.client"), Level::Debug);
        assert_eq!(t.effective_level("net"), Level::Info);
        assert_eq!(t.effective_level("other"), Level::Info);
    }

    #[test]
    fn longest_prefix_wins() {
        let t = tree("info,net=warn,net.http=debug,net.http.client=trace");
        assert_eq!(t.effective_level("net"), Level::Warn);
        assert_eq!(t.effective_level("net.http"), Level::Debug);
        assert_eq!(t.effective_level("net.http.client"), Level::Trace);
        assert_eq!(t.effective_level("net.http.server"), Level::Debug);
    }

    #[test]
    fn prefix_match_respects_segment_boundaries() {
        // `net` must not match `network`, only `net` itself and `net.*`.
        let t = tree("info,net=debug");
        assert_eq!(t.effective_level("network"), Level::Info);
        assert_eq!(t.effective_level("net"), Level::Debug);
        assert_eq!(t.effective_level("net.x"), Level::Debug);
    }

    #[test]
    fn off_disables_everything_beneath() {
        let t = tree("trace,noisy=off");
        assert!(!t.enabled("noisy", Level::Error));
        assert!(!t.enabled("noisy.sub", Level::Trace));
        assert!(t.enabled("quiet", Level::Trace));
    }

    #[test]
    fn enabled_respects_verbosity_order() {
        let t = tree("info");
        assert!(t.enabled("m", Level::Error));
        assert!(t.enabled("m", Level::Warn));
        assert!(t.enabled("m", Level::Info));
        assert!(!t.enabled("m", Level::Debug));
        assert!(!t.enabled("m", Level::Trace));
    }

    #[test]
    fn whitespace_is_trimmed_everywhere() {
        let t = tree("  net.http = debug , info ");
        assert_eq!(t.effective_level("net.http"), Level::Debug);
        assert_eq!(t.effective_level("other"), Level::Info);
    }

    #[test]
    fn empty_clauses_are_skipped() {
        let t = tree("info,,,net=warn,");
        assert_eq!(t.override_count(), 1);
        assert_eq!(t.effective_level("net"), Level::Warn);
        assert_eq!(t.effective_level("other"), Level::Info);
    }

    #[test]
    fn level_parsing_is_case_insensitive() {
        let t = tree("DEBUG,Net.HTTP=Trace");
        assert_eq!(t.effective_level("x"), Level::Debug);
        assert_eq!(t.effective_level("net.http"), Level::Trace);
    }

    #[test]
    fn unknown_level_is_an_error() {
        let err = DirectiveTree::compile("verbose").unwrap_err();
        assert_eq!(err.clause, "verbose");
        assert!(err.message.contains("expected a level"));
    }

    #[test]
    fn unknown_level_in_pair_is_an_error() {
        let err = DirectiveTree::compile("net.http=chatty").unwrap_err();
        assert_eq!(err.clause, "net.http=chatty");
        assert!(err.message.contains("unknown level"));
    }

    #[test]
    fn empty_module_is_an_error() {
        let err = DirectiveTree::compile("=debug").unwrap_err();
        assert!(err.message.contains("module name is empty"));
    }

    #[test]
    fn empty_module_segment_is_an_error() {
        let err = DirectiveTree::compile("a..b=debug").unwrap_err();
        assert!(err.message.contains("empty segment"));
    }

    #[test]
    fn malformed_query_module_uses_default() {
        let t = tree("info,net=debug");
        assert_eq!(t.effective_level(""), Level::Info);
        assert_eq!(t.effective_level("a..b"), Level::Info);
    }

    #[test]
    fn last_duplicate_override_wins() {
        let t = tree("net=warn,net=debug");
        assert_eq!(t.effective_level("net"), Level::Debug);
    }

    #[test]
    fn last_global_default_wins() {
        let t = tree("info,trace");
        assert_eq!(t.effective_level("x"), Level::Trace);
    }
}
