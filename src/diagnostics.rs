use crate::constants::{is_boolean_value, SystemdConstants};
use crate::parser::{utf16_len, SystemdDirective, SystemdSection, SystemdUnit};
use dashmap::DashMap;
use log::{debug, trace};
use std::collections::{HashMap, HashSet};
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, Position, Range, Uri};

#[derive(Debug)]
pub struct SystemdDiagnostics {
    diagnostics: DashMap<Uri, Vec<Diagnostic>>,
    valid_sections: HashSet<&'static str>,
    section_directives: HashMap<&'static str, HashSet<&'static str>>,
}

impl Default for SystemdDiagnostics {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemdDiagnostics {
    pub fn new() -> Self {
        let section_directives = SystemdConstants::section_directives()
            .iter()
            .map(|(&section, directives)| (section, directives.iter().copied().collect()))
            .collect();

        Self {
            diagnostics: DashMap::new(),
            valid_sections: SystemdConstants::valid_sections().iter().copied().collect(),
            section_directives,
        }
    }

    /// Validates `unit` and returns its diagnostics without storing them.
    pub fn diagnose(&self, unit: &SystemdUnit) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        for section in unit.sections.values() {
            self.validate_section(section, &mut diagnostics);
        }
        diagnostics
    }

    pub fn update(&self, uri: &Uri, unit: &SystemdUnit) {
        trace!("Updating diagnostics for {uri:?}");
        let diagnostics = self.diagnose(unit);
        debug!("Generated {} diagnostics for {:?}", diagnostics.len(), uri);
        self.diagnostics.insert(uri.clone(), diagnostics);
    }

    pub fn get_diagnostics(&self, uri: &Uri) -> Vec<Diagnostic> {
        self.diagnostics
            .get(uri)
            .map(|entry| entry.clone())
            .unwrap_or_default()
    }

    fn validate_section(&self, section: &SystemdSection, diagnostics: &mut Vec<Diagnostic>) {
        if !self.valid_sections.contains(section.name.as_str()) {
            let header_width = utf16_len(&section.name) + 2;
            let message = match self
                .valid_sections
                .iter()
                .find(|valid| valid.eq_ignore_ascii_case(&section.name))
            {
                Some(canonical) => format!(
                    "Unknown section: [{}]. Did you mean [{canonical}]?",
                    section.name
                ),
                None => format!("Unknown section: [{}]", section.name),
            };
            for &(header_line, _) in &section.line_ranges {
                diagnostics.push(Diagnostic {
                    range: Range::new(
                        Position::new(header_line, 0),
                        Position::new(header_line, header_width),
                    ),
                    message: message.clone(),
                    severity: Some(DiagnosticSeverity::WARNING),
                    ..Diagnostic::default()
                });
            }
            return;
        }

        if let Some(valid_directives) = self.section_directives.get(section.name.as_str()) {
            for directive in &section.directives {
                if !valid_directives.contains(directive.key.as_str()) {
                    let mut message = format!(
                        "Unknown directive '{}' in [{}] section",
                        directive.key, section.name
                    );
                    if let Some(canonical) = valid_directives
                        .iter()
                        .find(|valid| valid.eq_ignore_ascii_case(&directive.key))
                    {
                        message.push_str(&format!(". Did you mean '{canonical}'?"));
                    }
                    diagnostics.push(Diagnostic {
                        range: Range::new(
                            Position::new(directive.line_number, directive.column_range.0),
                            Position::new(directive.line_number, directive.column_range.1),
                        ),
                        severity: Some(DiagnosticSeverity::WARNING),
                        source: Some(SystemdConstants::APP_NAME.to_string()),
                        message,
                        ..Diagnostic::default()
                    });
                }

                self.validate_directive_value(section, directive, diagnostics);
            }
        }
    }

    fn validate_directive_value(
        &self,
        section: &SystemdSection,
        directive: &SystemdDirective,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        // An empty ExecStart= resets the command list, which is valid when a later ExecStart= follows.
        if section.name == "Service"
            && directive.key == "ExecStart"
            && directive.value.is_empty()
            && !section.directives.iter().any(|other| {
                other.key == "ExecStart"
                    && !other.value.is_empty()
                    && other.line_number > directive.line_number
            })
        {
            diagnostics.push(Self::create_value_diagnostic(
                directive,
                "ExecStart cannot be empty".to_string(),
            ));
            return;
        }

        if let Some(values) =
            SystemdConstants::valid_values_for_section(&section.name, &directive.key)
        {
            let value = directive.value.as_str();
            let is_valid = match directive.key.as_str() {
                // systemd accepts this alias for yes, but only documents disconnected.
                "PrivateTmp" if value == "connected" => true,
                "ProtectHostname" => match value.split_once(':') {
                    Some((mode, hostname)) => valid_hostname_assignment(mode, hostname),
                    None => value.is_empty() || value == "private" || is_boolean_value(value),
                },
                "StandardOutput" | "StandardError" => {
                    values.iter().any(|&v| value == v || value.starts_with(v))
                }
                _ => {
                    values.contains(&value)
                        || (values.contains(&"true")
                            && values.contains(&"false")
                            && is_boolean_value(value))
                }
            };

            if !is_valid {
                let expected = match directive.key.as_str() {
                    "ProtectHostname" => {
                        "a boolean, private, yes:<hostname>, private:<hostname>, or empty to reset"
                            .to_owned()
                    }
                    "PrivateTmp" => "a boolean, connected, or disconnected".to_owned(),
                    _ => values.join(", "),
                };
                diagnostics.push(Self::create_value_diagnostic(
                    directive,
                    format!(
                        "Invalid {} value '{}'. Valid values: {expected}",
                        directive.key, directive.value
                    ),
                ));
            }
        }
    }

    /// Error spanning the directive's value; an empty value is reported just after the `=`.
    fn create_value_diagnostic(directive: &SystemdDirective, message: String) -> Diagnostic {
        let range = match (directive.value_spans.first(), directive.value_spans.last()) {
            (Some(first), Some(last)) => Range::new(
                Position::new(first.line, first.start),
                Position::new(last.line, last.end),
            ),
            _ => {
                let after_equals =
                    Position::new(directive.line_number, directive.column_range.1 + 1);
                Range::new(after_equals, after_equals)
            }
        };

        Diagnostic {
            range,
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some(SystemdConstants::APP_NAME.to_string()),
            message,
            ..Diagnostic::default()
        }
    }
}

fn valid_hostname_assignment(mode: &str, hostname: &str) -> bool {
    if mode != "private"
        && !["yes", "true", "on", "1", "y", "t"]
            .iter()
            .any(|alias| mode.eq_ignore_ascii_case(alias))
    {
        return false;
    }

    // systemd expands unit specifiers before checking the 64-byte hostname limit.
    // Only the literal bytes are knowable without the host and unit instance.
    let mut literal_len = hostname.len();
    let mut bytes = hostname.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'%' => {
                // unit_full_printf() specifiers, including the common specifier tables.
                let Some(code) = bytes.next() else {
                    return false;
                };
                if !b"ABCDEGHIJLMNPRSTUVWYabcdfghijlmnopqrstuvwy".contains(&code) {
                    return false;
                }
                literal_len -= 2;
            }
            b'.' | b'-' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => {}
            _ => return false,
        }
    }
    literal_len <= 64
        && hostname
            .split('.')
            .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{DirectiveValueSpan, SystemdDirective, SystemdSection};
    use std::collections::HashMap;
    use tower_lsp_server::ls_types::{DiagnosticSeverity, Uri};

    fn create_test_unit(sections: Vec<(&str, Vec<(&str, &str)>)>) -> SystemdUnit {
        let mut unit_sections = HashMap::new();

        for (i, (section_name, directives)) in sections.iter().enumerate() {
            let mut section_directives = Vec::new();

            for (j, (key, value)) in directives.iter().enumerate() {
                let line_number = (i * 10 + j + 1) as u32;
                let value_start = key.len() as u32 + 1;
                let end_column = value_start + value.len() as u32;
                let spans = vec![DirectiveValueSpan {
                    line: line_number,
                    start: value_start,
                    end: end_column,
                }];

                section_directives.push(SystemdDirective {
                    key: key.to_string(),
                    value: value.to_string(),
                    line_number,
                    column_range: (0, key.len() as u32),
                    end_line_number: line_number,
                    value_spans: spans,
                });
            }

            unit_sections.insert(
                section_name.to_string(),
                SystemdSection {
                    name: section_name.to_string(),
                    directives: section_directives,
                    line_ranges: vec![(i as u32, (i + 1) as u32)],
                },
            );
        }

        SystemdUnit {
            sections: unit_sections,
            raw_text: String::new(),
        }
    }

    #[test]
    fn test_valid_unit_no_diagnostics() {
        let unit = create_test_unit(vec![
            ("Unit", vec![("Description", "Test service")]),
            (
                "Service",
                vec![("Type", "simple"), ("ExecStart", "/bin/test")],
            ),
            ("Install", vec![("WantedBy", "multi-user.target")]),
        ]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_invalid_section_diagnostic() {
        let unit = create_test_unit(vec![("InvalidSection", vec![("SomeKey", "SomeValue")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].message, "Unknown section: [InvalidSection]");
        assert_eq!(result[0].range.start.line, 0);
    }

    #[test]
    fn test_invalid_directive_diagnostic() {
        let unit = create_test_unit(vec![("Unit", vec![("InvalidDirective", "SomeValue")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].message,
            "Unknown directive 'InvalidDirective' in [Unit] section"
        );
        assert_eq!(result[0].severity, Some(DiagnosticSeverity::WARNING));
    }

    #[test]
    fn test_empty_execstart_diagnostic() {
        let unit = create_test_unit(vec![("Service", vec![("ExecStart", "")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].message, "ExecStart cannot be empty");
        assert_eq!(result[0].severity, Some(DiagnosticSeverity::ERROR));
    }

    #[test]
    fn test_empty_execstart_reset_followed_by_command() {
        let unit = create_test_unit(vec![(
            "Service",
            vec![("ExecStart", ""), ("ExecStart", "/usr/bin/new")],
        )]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert!(result.is_empty());
    }

    #[test]
    fn test_empty_execstart_after_command_is_reported() {
        let unit = create_test_unit(vec![(
            "Service",
            vec![("ExecStart", "/usr/bin/old"), ("ExecStart", "")],
        )]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].message, "ExecStart cannot be empty");
    }

    #[test]
    fn test_invalid_type_value_diagnostic() {
        let unit = create_test_unit(vec![("Service", vec![("Type", "invalid_type")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert!(result[0]
            .message
            .starts_with("Invalid Type value 'invalid_type'"));
        assert_eq!(result[0].severity, Some(DiagnosticSeverity::ERROR));
    }

    #[test]
    fn test_valid_killmode_values_in_all_kill_sections() {
        for section in ["Service", "Socket", "Mount", "Swap", "Scope"] {
            for value in ["control-group", "mixed", "process", "none"] {
                let unit = create_test_unit(vec![(section, vec![("KillMode", value)])]);

                let result = SystemdDiagnostics::new().diagnose(&unit);

                assert!(
                    result.is_empty(),
                    "KillMode={value} in [{section}] should be valid, got {result:?}"
                );
            }
        }
    }

    #[test]
    fn test_invalid_killmode_value_diagnostic() {
        for section in ["Service", "Socket", "Mount", "Swap", "Scope"] {
            let unit = create_test_unit(vec![(section, vec![("KillMode", "bogus")])]);

            let result = SystemdDiagnostics::new().diagnose(&unit);

            assert_eq!(result.len(), 1, "[{section}]");
            assert_eq!(
                result[0].message,
                "Invalid KillMode value 'bogus'. Valid values: control-group, mixed, process, none"
            );
            assert_eq!(result[0].severity, Some(DiagnosticSeverity::ERROR));
            // Test helper line is 1 in the first section; value starts after "KillMode=".
            assert_eq!(
                result[0].range,
                Range::new(Position::new(1, 9), Position::new(1, 14))
            );
        }
    }

    #[test]
    fn test_empty_killmode_value_diagnostic() {
        let unit = create_test_unit(vec![("Service", vec![("KillMode", "")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert!(result[0].message.starts_with("Invalid KillMode value ''"));
    }

    // Every spelling accepted by systemd's parse_boolean().
    const BOOLEAN_SPELLINGS: [&str; 12] = [
        "1", "yes", "y", "true", "t", "on", "0", "no", "n", "false", "f", "off",
    ];

    #[test]
    fn test_valid_boolean_values_for_accept_and_persistent() {
        for (section, key) in [("Socket", "Accept"), ("Timer", "Persistent")] {
            for value in BOOLEAN_SPELLINGS {
                let unit = create_test_unit(vec![(section, vec![(key, value)])]);

                let result = SystemdDiagnostics::new().diagnose(&unit);

                assert!(
                    result.is_empty(),
                    "{key}={value} in [{section}] should be valid, got {result:?}"
                );
            }
        }
    }

    #[test]
    fn test_invalid_boolean_value_for_accept_and_persistent() {
        for (section, key) in [("Socket", "Accept"), ("Timer", "Persistent")] {
            let unit = create_test_unit(vec![(section, vec![(key, "maybe")])]);

            let result = SystemdDiagnostics::new().diagnose(&unit);

            assert_eq!(result.len(), 1, "[{section}] {key}=");
            assert_eq!(
                result[0].message,
                format!(
                    "Invalid {key} value 'maybe'. \
                     Valid values: true, false, yes, no, 1, 0, on, off, y, n, t, f"
                )
            );
            assert_eq!(result[0].severity, Some(DiagnosticSeverity::ERROR));
            // Test helper line is 1 in the first section; value starts after "{key}=".
            let value_start = key.len() as u32 + 1;
            assert_eq!(
                result[0].range,
                Range::new(
                    Position::new(1, value_start),
                    Position::new(1, value_start + "maybe".len() as u32)
                )
            );
        }
    }

    #[test]
    fn test_all_boolean_spellings_valid_for_existing_boolean_directives() {
        for key in [
            "NoNewPrivileges",
            "PrivateTmp",
            "ProtectControlGroups",
            "ProtectHostname",
        ] {
            for value in BOOLEAN_SPELLINGS {
                let unit = create_test_unit(vec![("Service", vec![(key, value)])]);

                let result = SystemdDiagnostics::new().diagnose(&unit);

                assert!(
                    result.is_empty(),
                    "{key}={value} should be valid, got {result:?}"
                );
            }
        }
    }

    #[test]
    fn test_sandbox_modes() {
        let diagnostics = SystemdDiagnostics::new();
        for (key, value, valid) in [
            ("PrivateTmp", "connected", true),
            ("PrivateTmp", "disconnected", true),
            ("PrivateTmp", "CONNECTED", false),
            ("PrivateTmp", "", false),
            ("ProtectControlGroups", "private", true),
            ("ProtectControlGroups", "strict", true),
            ("ProtectControlGroups", "Strict", false),
            ("ProtectControlGroups", "", false),
            ("ProtectHostname", "private", true),
            ("ProtectHostname", "Private", false),
            ("ProtectHostname", "", true),
        ] {
            for section in ["Service", "Socket", "Mount", "Swap"] {
                let unit = create_test_unit(vec![(section, vec![(key, value)])]);
                let result = diagnostics.diagnose(&unit);
                assert_eq!(
                    result.is_empty(),
                    valid,
                    "[{section}] {key}={value}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn test_protect_hostname_suffix() {
        let diagnostics = SystemdDiagnostics::new();
        let check = |value: &str, valid: bool| {
            let unit = create_test_unit(vec![("Service", vec![("ProtectHostname", value)])]);
            let result = diagnostics.diagnose(&unit);
            assert_eq!(
                result.is_empty(),
                valid,
                "ProtectHostname={value}: {result:?}"
            );
        };
        for mode in ["private", "YeS", "TRUE", "On", "1", "y", "T"] {
            check(&format!("{mode}:my-host.example.com"), true);
        }
        check("private:%i", true);
        check("yes:node-%H", true);
        check(&format!("yes:{}", "a".repeat(64)), true);
        check(&format!("yes:{}", "a".repeat(65)), false);
        // %i expands to an empty string for a non-instantiated unit.
        check(&format!("yes:{}%i", "a".repeat(64)), true);
        check(&format!("yes:{}%i", "a".repeat(65)), false);
        for value in [
            "no:node",
            "OFF:node",
            "Private:node",
            ":node",
            "yes:",
            "yes:a:b",
            "yes:-bad",
            "yes:bad-.test",
            "yes:a..b",
            "yes:a.",
            "yes:a_b",
            "yes:%Z",
            "yes:%%",
        ] {
            check(value, false);
        }
    }

    #[test]
    fn test_section_specific_enum_values() {
        let cases: [(&str, &str, &[&str]); 4] = [
            ("Service", "ExitType", &["main", "cgroup"]),
            ("Service", "OOMPolicy", &["continue", "stop", "kill"]),
            ("Scope", "OOMPolicy", &["continue", "stop", "kill"]),
            ("Unit", "CollectMode", &["inactive", "inactive-or-failed"]),
        ];

        for (section, key, values) in cases {
            for value in values {
                let unit = create_test_unit(vec![(section, vec![(key, value)])]);
                let result = SystemdDiagnostics::new().diagnose(&unit);
                assert!(
                    result.is_empty(),
                    "{key}={value} in [{section}] should be valid, got {result:?}"
                );
            }

            let unit = create_test_unit(vec![(section, vec![(key, "bogus")])]);
            let result = SystemdDiagnostics::new().diagnose(&unit);
            assert_eq!(result.len(), 1, "[{section}] {key}=bogus");
            assert_eq!(
                result[0].message,
                format!(
                    "Invalid {key} value 'bogus'. Valid values: {}",
                    values.join(", ")
                )
            );
            assert_eq!(result[0].severity, Some(DiagnosticSeverity::ERROR));
        }
    }

    #[test]
    fn test_miscased_section_suggests_canonical_name() {
        let unit = create_test_unit(vec![("service", vec![("ExecStart", "/bin/true")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].message,
            "Unknown section: [service]. Did you mean [Service]?"
        );
    }

    #[test]
    fn test_miscased_directive_suggests_canonical_name() {
        let unit = create_test_unit(vec![("Service", vec![("execstart", "/bin/true")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].message,
            "Unknown directive 'execstart' in [Service] section. Did you mean 'ExecStart'?"
        );
    }

    #[test]
    fn test_directive_from_another_section_has_no_suggestion() {
        // Restart= is a known global value key, but not a [Unit] directive.
        let unit = create_test_unit(vec![("Unit", vec![("restart", "always")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].message,
            "Unknown directive 'restart' in [Unit] section"
        );
    }
    #[test]
    fn test_boolean_values_are_case_insensitive() {
        for (key, value) in [
            ("NoNewPrivileges", "YES"),
            ("NoNewPrivileges", "ON"),
            ("NoNewPrivileges", "True"),
            ("PrivateTmp", "YES"),
            ("PrivateTmp", "ON"),
            ("PrivateTmp", "True"),
            ("NoNewPrivileges", "YeS"),
            ("PrivateTmp", "TrUe"),
            ("ProtectHome", "ON"),
        ] {
            let unit = create_test_unit(vec![("Service", vec![(key, value)])]);

            let result = SystemdDiagnostics::new().diagnose(&unit);

            assert!(
                result.is_empty(),
                "{key}={value} should be valid, got {result:?}"
            );
        }
    }

    #[test]
    fn test_invalid_boolean_value_is_rejected() {
        let unit = create_test_unit(vec![("Service", vec![("NoNewPrivileges", "maybe")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert!(!result.is_empty());
    }

    #[test]
    fn test_boolean_value_is_not_valid_for_enum() {
        let unit = create_test_unit(vec![("Service", vec![("KillMode", "YES")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert!(!result.is_empty());
    }

    #[test]
    fn test_boolean_value_is_not_valid_for_restart_enum() {
        let unit = create_test_unit(vec![("Service", vec![("Restart", "YES")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert!(!result.is_empty());
    }

    #[test]
    fn test_socket_accept_boolean_is_case_insensitive() {
        let unit = create_test_unit(vec![("Socket", vec![("Accept", "YES")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert!(result.is_empty(), "Got {result:?}");
    }

    #[test]
    fn test_timer_persistent_boolean_is_case_insensitive() {
        let unit = create_test_unit(vec![("Timer", vec![("Persistent", "ON")])]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert!(result.is_empty(), "Got {result:?}");
    }

    #[test]
    fn test_multiple_diagnostics() {
        let unit = create_test_unit(vec![
            ("InvalidSection", vec![("SomeKey", "SomeValue")]),
            ("Unit", vec![("InvalidDirective", "SomeValue")]),
            ("Service", vec![("ExecStart", ""), ("Type", "invalid_type")]),
        ]);

        let result = SystemdDiagnostics::new().diagnose(&unit);

        assert!(result.len() >= 3);
    }

    #[test]
    fn test_diagnostics_persistence() {
        let diagnostics = SystemdDiagnostics::new();
        let uri1 = "file:///test1.service".parse::<Uri>().unwrap();
        let uri2 = "file:///test2.service".parse::<Uri>().unwrap();

        let unit1 = create_test_unit(vec![("InvalidSection", vec![("SomeKey", "SomeValue")])]);
        let unit2 = create_test_unit(vec![("Unit", vec![("Description", "Valid service")])]);

        diagnostics.update(&uri1, &unit1);
        diagnostics.update(&uri2, &unit2);

        let result1 = diagnostics.get_diagnostics(&uri1);
        let result2 = diagnostics.get_diagnostics(&uri2);

        assert_eq!(result1.len(), 1);
        assert_eq!(result2.len(), 0);
    }
}
