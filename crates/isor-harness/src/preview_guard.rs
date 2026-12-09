//! Disjoint runtime `.isor/` write-path guard and `.isor-cache/preview/` file staging helper.

use std::path::{Path, PathBuf};

use isor_protocol::{CrewRole, ProtocolError, validate_role_isor_write_path};
use isor_session::{
    SessionState, preview_staging_dir, remove_role_preview_file, stage_role_preview_file,
    stage_role_preview_state,
};

use crate::error::HarnessError;

/// Enforces disjoint runtime `.isor/` ownership (`AGENTS.md` §4.4) for a fixed [`CrewRole`],
/// ensuring role drafts only ever write inside `<project>.isor/.isor-cache/preview/<owned_rel_path>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewFileGuard {
    role: CrewRole,
    project_dir: Option<PathBuf>,
}

impl PreviewFileGuard {
    /// Creates a guard scoped to `role` with an optional open `<name>.isor/` project root.
    #[must_use]
    pub const fn new(role: CrewRole, project_dir: Option<PathBuf>) -> Self {
        Self { role, project_dir }
    }

    /// Creates a guard scoped to `role` bound to an open `<name>.isor/` project directory.
    #[must_use]
    pub fn for_project(role: CrewRole, project_dir: impl Into<PathBuf>) -> Self {
        Self {
            role,
            project_dir: Some(project_dir.into()),
        }
    }

    #[must_use]
    pub const fn role(&self) -> CrewRole {
        self.role
    }

    #[must_use]
    pub fn project_dir(&self) -> Option<&Path> {
        self.project_dir.as_deref()
    }

    /// Validates that `self.role` is permitted to write `rel_path` (`session.toml`, `scores/*.score`,
    /// `racks/*.rack.toml`, or `mixer.toml`), rejecting traversal and cross-role writes immediately.
    pub fn validate_write_path(&self, rel_path: &str) -> Result<(), ProtocolError> {
        validate_role_isor_write_path(self.role, rel_path)
    }

    /// Validates `rel_path` against `self.role` and resolves `<project_dir>/.isor-cache/preview/<rel_path>`
    /// when a project directory is open.
    pub fn resolve_staged_path(&self, rel_path: &str) -> Result<Option<PathBuf>, ProtocolError> {
        self.validate_write_path(rel_path)?;
        Ok(self
            .project_dir
            .as_deref()
            .map(|dir| preview_staging_dir(dir).join(rel_path)))
    }

    /// Validates `rel_path` and atomically stages raw `contents` into `.isor-cache/preview/<rel_path>`
    /// when a project directory is open.
    pub fn stage_bytes(
        &self,
        rel_path: &str,
        contents: &[u8],
    ) -> Result<Option<PathBuf>, HarnessError> {
        self.validate_write_path(rel_path)?;
        match self.project_dir {
            Some(ref dir) => {
                let path = stage_role_preview_file(dir, self.role, rel_path, contents)?;
                Ok(Some(path))
            }
            None => Ok(None),
        }
    }

    /// Validates `rel_path` and atomically renders & stages the owned artifact from `state`
    /// into `.isor-cache/preview/<rel_path>` when a project directory is open.
    pub fn stage_state(
        &self,
        rel_path: &str,
        state: &SessionState,
    ) -> Result<Option<PathBuf>, HarnessError> {
        self.validate_write_path(rel_path)?;
        match self.project_dir {
            Some(ref dir) => {
                let path = stage_role_preview_state(dir, self.role, rel_path, state)?;
                Ok(Some(path))
            }
            None => Ok(None),
        }
    }

    /// Validates `rel_path` and removes `.isor-cache/preview/<rel_path>` if present.
    pub fn remove_staged(&self, rel_path: &str) -> Result<(), HarnessError> {
        self.validate_write_path(rel_path)?;
        if let Some(ref dir) = self.project_dir {
            remove_role_preview_file(dir, self.role, rel_path)?;
        }
        Ok(())
    }
}
