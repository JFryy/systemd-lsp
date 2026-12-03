use log::debug;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use tower_lsp_server::ls_types::{GotoDefinitionResponse, Location, Position, Range, Uri};

use crate::constants::SystemdConstants;
use crate::parser::SystemdParser;

/// Serves section documentation as Markdown files in a per-process directory, one
/// stable file per section, so editor tabs and back-navigation keep their content.
#[derive(Debug)]
pub struct SystemdDefinitionProvider {
    /// Preferred directory name; the directory actually used is claimed on first request.
    preferred_dir: Option<PathBuf>,
    /// Directory this instance created and still owns. Only this one is written to or
    /// removed; cleanup releases it, and a later request claims a fresh one.
    owned_dir: Mutex<Option<PathBuf>>,
}

/// The temp directory, canonicalized so returned file URIs match what editors resolve
/// (e.g. /private/var on macOS).
fn canonical_temp_dir() -> std::io::Result<PathBuf> {
    std::env::temp_dir()
        .canonicalize()
        .map(strip_verbatim_prefix)
}

/// Removes the Windows `\\?\` prefix that `canonicalize` adds, which does not survive
/// conversion to a file URI. Other paths are returned unchanged.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(local) = text.strip_prefix(r"\\?\") {
        PathBuf::from(local)
    } else {
        path
    }
}

impl Default for SystemdDefinitionProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemdDefinitionProvider {
    pub fn new() -> Self {
        let preferred_dir = match canonical_temp_dir() {
            Ok(temp_dir) => Some(temp_dir.join(format!("systemd-lsp-{}", std::process::id()))),
            Err(e) => {
                debug!("Failed to get temp directory: {e}");
                None
            }
        };
        Self {
            preferred_dir,
            owned_dir: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn with_docs_dir(docs_dir: PathBuf) -> Self {
        Self {
            preferred_dir: Some(docs_dir),
            owned_dir: Mutex::new(None),
        }
    }

    #[cfg(unix)]
    fn private_dir_builder() -> std::fs::DirBuilder {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    }

    #[cfg(not(unix))]
    fn private_dir_builder() -> std::fs::DirBuilder {
        std::fs::DirBuilder::new()
    }

    /// Creates a fresh private directory at `preferred` or a numbered variant of it.
    /// Never reuses an existing directory, so files we write and later delete are our own.
    fn claim_dir(preferred: &Path) -> Option<PathBuf> {
        for attempt in 0..16 {
            let candidate = if attempt == 0 {
                preferred.to_path_buf()
            } else {
                let mut name = preferred.as_os_str().to_owned();
                name.push(format!("-{attempt}"));
                PathBuf::from(name)
            };

            match Self::private_dir_builder().create(&candidate) {
                Ok(()) => return Some(candidate),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    debug!("Failed to create {candidate:?}: {e}");
                    return None;
                }
            }
        }
        debug!("No free documentation directory near {preferred:?}");
        None
    }

    pub fn get_definition(
        &self,
        parser: &SystemdParser,
        uri: &Uri,
        position: &Position,
    ) -> Option<GotoDefinitionResponse> {
        debug!(
            "Definition request at {}:{} in {:?}",
            position.line, position.character, uri
        );

        let parsed = parser.get_parsed_document(uri)?;

        debug!(
            "Found parsed document with {} sections",
            parsed.sections.len()
        );
        for (name, section) in &parsed.sections {
            debug!("Section '{}' at lines {:?}", name, section.line_ranges);
        }

        // Only handle section headers for go-to definition
        if let Some(section_name) = parser.get_section_header_at_position(&parsed, position) {
            debug!("Found section header '{section_name}' at position");
            return self.get_section_man_page_definition(&section_name);
        } else {
            debug!(
                "No section header found at position {}:{}",
                position.line, position.character
            );
        }

        None
    }

    fn get_section_man_page_definition(
        &self,
        section_name: &str,
    ) -> Option<GotoDefinitionResponse> {
        let docs = SystemdConstants::section_documentation();
        let Some(section) = docs
            .keys()
            .find(|key| key.eq_ignore_ascii_case(section_name))
        else {
            debug!("No documentation available for section: {section_name}");
            return None;
        };
        let content = docs[section];

        // Held through the write so cleanup cannot remove the directory mid-request.
        let mut owned_dir = self
            .owned_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if owned_dir.is_none() {
            *owned_dir = Self::claim_dir(self.preferred_dir.as_deref()?);
        }
        let doc_file = owned_dir
            .as_deref()?
            .join(format!("{}.md", section.to_lowercase()));
        if std::fs::read_to_string(&doc_file).ok().as_deref() != Some(content) {
            if let Err(e) = std::fs::write(&doc_file, content) {
                debug!("Failed to write {section} documentation: {e}");
                return None;
            }
            debug!("Wrote {section} documentation to {doc_file:?}");
        }

        let uri = Uri::from_file_path(&doc_file)?;
        Some(GotoDefinitionResponse::Scalar(Location::new(
            uri,
            Range::default(),
        )))
    }

    /// Get embedded documentation for a section
    pub fn get_embedded_documentation(&self, section_key: &str) -> Option<&'static str> {
        SystemdConstants::section_documentation_for(section_key)
    }

    /// Removes the documentation directory this instance created, if any.
    pub fn cleanup_temp_files(&self) {
        let owned_dir = self
            .owned_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(docs_dir) = owned_dir {
            match std::fs::remove_dir_all(&docs_dir) {
                Ok(()) => debug!("Cleaned up {docs_dir:?}"),
                Err(e) => debug!("Failed to remove {docs_dir:?}: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::SystemdParser;
    use tower_lsp_server::ls_types::{Position, Uri};

    #[test]
    fn test_embedded_documentation_exists() {
        let docs = SystemdConstants::section_documentation();

        // Test that all expected documentation is present and not empty
        let expected_sections = vec![
            "Unit",
            "Service",
            "Install",
            "Socket",
            "Timer",
            "Mount",
            "Path",
            "Swap",
            "Automount",
            "Slice",
            "Scope",
        ];

        for section in expected_sections {
            assert!(docs.contains_key(section), "{section} should exist");
            assert!(
                !docs[section].is_empty(),
                "{section} docs should not be empty"
            );
        }
    }

    #[test]
    fn test_get_definition_for_valid_section() {
        let provider = SystemdDefinitionProvider::new();
        let parser = SystemdParser::new();
        let content = "[Unit]\nDescription=Test service\n\n[Service]\nType=simple\n";
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        parser.update_document(&uri, content);

        let result = provider.get_definition(&parser, &uri, &Position::new(0, 0));

        let Some(GotoDefinitionResponse::Scalar(location)) = result else {
            panic!("expected a scalar location, got {result:?}");
        };
        let uri_text = location.uri.to_string();
        assert!(
            !uri_text.contains('?'),
            "file URI must not carry a verbatim path prefix: {uri_text}"
        );
        let path = location.uri.to_file_path().unwrap();
        assert_eq!(path.file_name().unwrap(), "unit.md");
        let dir_name = path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        assert!(dir_name.starts_with(&format!("systemd-lsp-{}", std::process::id())));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            SystemdConstants::section_documentation()["Unit"]
        );
        provider.cleanup_temp_files();
    }

    #[test]
    fn test_strip_verbatim_prefix() {
        for (input, expected) in [
            (r"\\?\C:\Users\me\Temp", r"C:\Users\me\Temp"),
            (r"\\?\UNC\server\share\Temp", r"\\server\share\Temp"),
            (r"C:\Users\me\Temp", r"C:\Users\me\Temp"),
            ("/private/var/folders/tmp", "/private/var/folders/tmp"),
        ] {
            assert_eq!(
                strip_verbatim_prefix(PathBuf::from(input)),
                PathBuf::from(expected)
            );
        }
    }

    fn definition_path(
        provider: &SystemdDefinitionProvider,
        parser: &SystemdParser,
        uri: &Uri,
        line: u32,
    ) -> PathBuf {
        match provider.get_definition(parser, uri, &Position::new(line, 0)) {
            Some(GotoDefinitionResponse::Scalar(location)) => {
                location.uri.to_file_path().unwrap().into_owned()
            }
            other => panic!("expected a scalar location, got {other:?}"),
        }
    }

    /// A fresh directory created by the test and removed on drop; providers under test
    /// claim directories inside it, so tests never touch paths they did not create.
    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = canonical_temp_dir().unwrap().join(format!(
                "systemd-lsp-test-{}-{name}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn docs_dir(&self) -> PathBuf {
            self.0.join("docs")
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_each_section_gets_its_own_stable_file() {
        let root = TestRoot::new("stable");
        let dir = root.docs_dir();
        let provider = SystemdDefinitionProvider::with_docs_dir(dir.clone());
        let parser = SystemdParser::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        parser.update_document(&uri, "[Service]\nType=simple\n\n[unit]\nDescription=x\n");

        let service = definition_path(&provider, &parser, &uri, 0);
        let unit = definition_path(&provider, &parser, &uri, 3);

        assert_eq!(service, dir.join("service.md"));
        assert_eq!(unit, dir.join("unit.md"));
        assert_eq!(definition_path(&provider, &parser, &uri, 0), service);
        assert_eq!(
            std::fs::read_to_string(&service).unwrap(),
            SystemdConstants::section_documentation()["Service"]
        );

        provider.cleanup_temp_files();
        assert!(!dir.exists());
    }

    #[test]
    fn test_instances_never_share_or_delete_each_others_dirs() {
        let root = TestRoot::new("shared");
        let dir = root.docs_dir();
        let first = SystemdDefinitionProvider::with_docs_dir(dir.clone());
        let second = SystemdDefinitionProvider::with_docs_dir(dir.clone());
        let parser = SystemdParser::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        parser.update_document(&uri, "[Service]\nType=simple\n");

        let first_file = definition_path(&first, &parser, &uri, 0);
        let second_file = definition_path(&second, &parser, &uri, 0);
        assert_eq!(first_file, dir.join("service.md"));
        assert_eq!(
            second_file,
            PathBuf::from(format!("{}-1", dir.display())).join("service.md")
        );

        first.cleanup_temp_files();
        assert!(!dir.exists());
        assert!(second_file.exists());
        second.cleanup_temp_files();
        assert!(!second_file.exists());
    }

    #[test]
    fn test_cleanup_releases_the_directory() {
        let root = TestRoot::new("reclaim");
        let dir = root.docs_dir();
        let first = SystemdDefinitionProvider::with_docs_dir(dir.clone());
        let second = SystemdDefinitionProvider::with_docs_dir(dir.clone());
        let parser = SystemdParser::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        parser.update_document(&uri, "[Service]\nType=simple\n");

        assert_eq!(
            definition_path(&first, &parser, &uri, 0),
            dir.join("service.md")
        );
        first.cleanup_temp_files();

        // The same path is now legitimately claimed by another instance.
        let second_file = definition_path(&second, &parser, &uri, 0);
        assert_eq!(second_file, dir.join("service.md"));

        first.cleanup_temp_files();
        assert!(second_file.exists());

        let first_again = definition_path(&first, &parser, &uri, 0);
        assert_ne!(first_again, second_file);

        first.cleanup_temp_files();
        second.cleanup_temp_files();
    }

    #[test]
    fn test_existing_directory_is_never_used_or_removed() {
        let root = TestRoot::new("foreign");
        let dir = root.docs_dir();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("service.md"), "not ours").unwrap();
        let provider = SystemdDefinitionProvider::with_docs_dir(dir.clone());

        // No documentation served yet, so nothing was created and nothing may be removed.
        provider.cleanup_temp_files();
        assert!(dir.join("service.md").exists());

        let parser = SystemdParser::new();
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        parser.update_document(&uri, "[Service]\nType=simple\n");
        let served = definition_path(&provider, &parser, &uri, 0);
        assert_ne!(served.parent().unwrap(), dir);

        provider.cleanup_temp_files();
        assert_eq!(
            std::fs::read_to_string(dir.join("service.md")).unwrap(),
            "not ours"
        );
        assert!(!served.exists());
    }

    #[test]
    fn test_get_definition_for_invalid_position() {
        let provider = SystemdDefinitionProvider::new();
        let parser = SystemdParser::new();

        let content = "[Unit]\nDescription=Test service\n";
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        parser.update_document(&uri, content);

        // Line 1 is not a section header
        let result = provider.get_definition(&parser, &uri, &Position::new(1, 0));
        assert!(result.is_none());
    }

    #[test]
    fn test_get_definition_for_unknown_section() {
        let provider = SystemdDefinitionProvider::new();
        let parser = SystemdParser::new();

        // Create a file with an unknown section type
        let content = "[Unknown]\nSomeDirective=value\n";
        let uri = "file:///test.service".parse::<Uri>().unwrap();
        parser.update_document(&uri, content);

        let result = provider.get_definition(&parser, &uri, &Position::new(0, 0));
        assert!(result.is_none());
    }

    #[test]
    fn test_get_definition_case_insensitive() {
        let root = TestRoot::new("case");
        let provider = SystemdDefinitionProvider::with_docs_dir(root.docs_dir());
        let parser = SystemdParser::new();

        // Test with different case variations
        let test_cases = ["[UNIT]", "[Unit]", "[unit]"];

        for (i, section_header) in test_cases.iter().enumerate() {
            let content = format!("{section_header}\nDescription=Test\n");
            let uri = format!("file:///test_{i}.service").parse::<Uri>().unwrap();
            parser.update_document(&uri, &content);

            let result = provider.get_definition(&parser, &uri, &Position::new(0, 0));
            assert!(
                result.is_some(),
                "Failed for section header: {section_header}"
            );
        }
        provider.cleanup_temp_files();
    }

    #[test]
    fn test_documentation_content_quality() {
        let docs = SystemdConstants::section_documentation();

        // Test that documentation contains useful content
        let unit_docs = docs["Unit"];
        assert!(unit_docs.len() > 100, "Unit docs should be substantial");
        assert!(unit_docs.contains("[Unit]"));

        let service_docs = docs["Service"];
        assert!(
            service_docs.len() > 100,
            "Service docs should be substantial"
        );
        assert!(service_docs.contains("[Service]"));

        let install_docs = docs["Install"];
        assert!(
            install_docs.len() > 100,
            "Install docs should be substantial"
        );
        assert!(install_docs.contains("[Install]"));
    }
}
