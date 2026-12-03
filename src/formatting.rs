use crate::parser::{lsp_u32, utf16_len};
use log::{debug, trace};
use tower_lsp_server::ls_types::{Position, Range, TextEdit, Uri};

#[derive(Debug, Default)]
pub struct SystemdFormatter;

impl SystemdFormatter {
    pub fn new() -> Self {
        Self
    }

    pub fn format_document(&self, uri: &Uri, text: &str) -> Vec<TextEdit> {
        debug!("Formatting document: {uri:?}");
        trace!("Document text length: {}", text.len());

        let formatted_content = self.apply_opinionated_formatting(text);

        // If content changed, replace the entire document
        if formatted_content != text {
            vec![TextEdit {
                range: Range::new(
                    Position::new(0, 0),
                    Position::new(lsp_u32(text.lines().count()), 0),
                ),
                new_text: formatted_content,
            }]
        } else {
            vec![]
        }
    }

    /// Applies the per-line rules to the lines touched by `range`. Blank-line and
    /// section-spacing rules depend on neighbouring lines, so only whole-document
    /// formatting applies them.
    pub fn format_range(&self, uri: &Uri, text: &str, range: Range) -> Vec<TextEdit> {
        debug!("Formatting range in document: {uri:?}");

        let first = range.start.line;
        // A selection ending at column 0 does not include that line.
        let last = if range.end.character == 0 && range.end.line > first {
            range.end.line - 1
        } else {
            range.end.line
        };

        text.lines()
            .enumerate()
            .map(|(index, line)| (lsp_u32(index), line))
            .filter(|&(line_number, line)| {
                (first..=last).contains(&line_number) && !line.trim().is_empty()
            })
            .filter_map(|(line_number, line)| {
                let formatted = Self::format_line(line.trim());
                (formatted != line).then(|| TextEdit {
                    range: Range::new(
                        Position::new(line_number, 0),
                        Position::new(line_number, utf16_len(line)),
                    ),
                    new_text: formatted,
                })
            })
            .collect()
    }

    /// Formats a single non-empty, already trimmed line.
    fn format_line(trimmed: &str) -> String {
        let is_comment = trimmed.starts_with(['#', ';']);
        let is_header = trimmed.starts_with('[') && trimmed.ends_with(']');
        match trimmed.find('=') {
            // Opinionated formatting: no spaces around equals
            Some(equals_pos) if !is_comment && !is_header => format!(
                "{}={}",
                trimmed[..equals_pos].trim(),
                trimmed[equals_pos + 1..].trim()
            ),
            _ => trimmed.to_string(),
        }
    }

    fn apply_opinionated_formatting(&self, content: &str) -> String {
        let lines: Vec<&str> = content.lines().collect();
        let mut result = Vec::new();
        let mut in_section = false;
        let mut previous_was_section = false;

        for line in lines.iter() {
            let trimmed = line.trim();

            // Skip completely empty lines - we'll add them back strategically
            if trimmed.is_empty() {
                continue;
            }

            // Handle section headers
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                // Add single blank line before section (except for first section)
                if in_section || previous_was_section {
                    result.push(String::new());
                }

                result.push(trimmed.to_string());
                in_section = true;
                previous_was_section = true;
                continue;
            }

            // Comments, directives and any other lines
            let is_comment = trimmed.starts_with(['#', ';']);
            result.push(Self::format_line(trimmed));
            if !is_comment {
                previous_was_section = false;
            }
        }

        // Join with newlines and ensure file ends with single newline
        let mut formatted = result.join("\n");
        if !formatted.is_empty() && !formatted.ends_with('\n') {
            formatted.push('\n');
        }

        formatted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_opinionated_formatting_section_spacing() {
        let formatter = SystemdFormatter::new();
        let input = "[Unit]\nDescription=Test\n[Service]\nType=simple\n[Install]\nWantedBy=multi-user.target\n";
        let expected = "[Unit]\nDescription=Test\n\n[Service]\nType=simple\n\n[Install]\nWantedBy=multi-user.target\n";

        let formatted = formatter.apply_opinionated_formatting(input);
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_opinionated_formatting_no_spaces_around_equals() {
        let formatter = SystemdFormatter::new();
        let input = "[Unit]\nDescription = Test Service\nAfter =  network.target\nWants=   network-online.target\n";
        let expected =
            "[Unit]\nDescription=Test Service\nAfter=network.target\nWants=network-online.target\n";

        let formatted = formatter.apply_opinionated_formatting(input);
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_opinionated_formatting_preserves_comments() {
        let formatter = SystemdFormatter::new();
        let input = "# This is a comment\n[Unit]\n# Another comment\nDescription=Test\n";
        let expected = "# This is a comment\n[Unit]\n# Another comment\nDescription=Test\n";

        let formatted = formatter.apply_opinionated_formatting(input);
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_opinionated_formatting_preserves_semicolon_comments() {
        let formatter = SystemdFormatter::new();
        let input = "[Service]\n  ; Restart = always\nType=simple\n";
        let expected = "[Service]\n; Restart = always\nType=simple\n";

        let formatted = formatter.apply_opinionated_formatting(input);
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_opinionated_formatting_removes_extra_blank_lines() {
        let formatter = SystemdFormatter::new();
        let input = "\n\n[Unit]\n\n\nDescription=Test\n\n\n\n[Service]\n\n\nType=simple\n\n\n";
        let expected = "[Unit]\nDescription=Test\n\n[Service]\nType=simple\n";

        let formatted = formatter.apply_opinionated_formatting(input);
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_opinionated_formatting_single_section() {
        let formatter = SystemdFormatter::new();
        let input = "[Unit]\nDescription=Test\nAfter=network.target\n";
        let expected = "[Unit]\nDescription=Test\nAfter=network.target\n";

        let formatted = formatter.apply_opinionated_formatting(input);
        assert_eq!(formatted, expected);
    }

    #[test]
    fn test_format_document_integration() {
        let formatter = SystemdFormatter::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        let input = "[Unit]\nDescription = Test\n[Service]\nType = simple\n";

        let edits = formatter.format_document(&uri, input);
        assert_eq!(edits.len(), 1);

        let expected = "[Unit]\nDescription=Test\n\n[Service]\nType=simple\n";
        assert_eq!(edits[0].new_text, expected);
    }

    #[test]
    fn test_format_document_no_changes_needed() {
        let formatter = SystemdFormatter::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        let input = "[Unit]\nDescription=Test\n\n[Service]\nType=simple\n";

        let edits = formatter.format_document(&uri, input);
        assert_eq!(edits.len(), 0);
    }

    fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        for edit in edits {
            assert_eq!(edit.range.start.line, edit.range.end.line);
            assert_eq!(edit.range.start.character, 0);
            lines[edit.range.start.line as usize] = edit.new_text.clone();
        }
        lines.join("\n") + "\n"
    }

    #[test]
    fn test_format_range_only_touches_selected_lines() {
        let formatter = SystemdFormatter::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        let input = "[Unit]\nDescription = Test\n[Service]\n  Type = simple\nExecStart = /bin/true\n\n\nRestart = always\n";
        let range = Range::new(Position::new(3, 0), Position::new(4, 5));

        let edits = formatter.format_range(&uri, input, range);

        assert!(edits
            .iter()
            .all(|edit| (3..=4).contains(&edit.range.start.line)));
        assert_eq!(
            apply_edits(input, &edits),
            "[Unit]\nDescription = Test\n[Service]\nType=simple\nExecStart=/bin/true\n\n\nRestart = always\n"
        );
    }

    #[test]
    fn test_format_range_excludes_line_when_selection_ends_at_column_zero() {
        let formatter = SystemdFormatter::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        let input = "[Service]\nType = simple\nRestart = always\n";
        let range = Range::new(Position::new(1, 0), Position::new(2, 0));

        let edits = formatter.format_range(&uri, input, range);

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].range.start.line, 1);
        assert_eq!(edits[0].new_text, "Type=simple");
    }

    #[test]
    fn test_format_range_keeps_blank_lines_and_ignores_formatted_lines() {
        let formatter = SystemdFormatter::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        let input = "[Unit]\nDescription=Test\n\n\n[Service]\nType=simple\n";
        let range = Range::new(Position::new(0, 0), Position::new(5, 11));

        assert!(formatter.format_range(&uri, input, range).is_empty());
    }

    #[test]
    fn test_format_range_edit_ends_at_utf16_line_length() {
        let formatter = SystemdFormatter::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        let input = "[Unit]\nDescription = café 🚀\n";
        let range = Range::new(Position::new(1, 0), Position::new(1, 0));

        let edits = formatter.format_range(&uri, input, range);

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].range.end, Position::new(1, 21));
        assert_eq!(edits[0].new_text, "Description=café 🚀");
    }

    #[test]
    fn test_opinionated_formatting_no_blank_lines_within_sections() {
        let formatter = SystemdFormatter::new();
        let input = "[Unit]\nDescription=Test\n\nAfter=network.target\n\n\n[Service]\nType=simple\n\nExecStart=/bin/test\n\nRestart=always\n";
        let expected = "[Unit]\nDescription=Test\nAfter=network.target\n\n[Service]\nType=simple\nExecStart=/bin/test\nRestart=always\n";

        let formatted = formatter.apply_opinionated_formatting(input);
        assert_eq!(formatted, expected);
    }
}
