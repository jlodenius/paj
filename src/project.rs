use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::{fs, io};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub fn git_branch(root: &Path) -> io::Result<Option<String>> {
    let output = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("git branch failed"));
    }

    let branch = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let branch = branch.trim();
    Ok((!branch.is_empty()).then(|| branch.to_owned()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Project {
    pub id: String,
    pub root: PathBuf,
}

impl Project {
    pub fn discover(cwd: &Path) -> Result<Self, ProjectError> {
        let cwd = cwd
            .canonicalize()
            .map_err(|source| ProjectError::Canonicalize {
                path: cwd.to_path_buf(),
                source,
            })?;
        let root = git_root(&cwd).unwrap_or(cwd);
        let hash = blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex();

        Ok(Self {
            id: hash[..16].to_owned(),
            root,
        })
    }

    pub fn resolve(reference: &str) -> Result<Self, ProjectError> {
        if reference.trim().is_empty() || Path::new(reference.trim()).is_absolute() {
            return Self::resolve_in(reference, Vec::new());
        }
        let roots = project_search_roots()?;
        if roots.is_empty() {
            return Err(ProjectError::NoSearchRoots);
        }
        Self::resolve_in(reference, roots)
    }

    pub fn resolve_in(reference: &str, roots: Vec<PathBuf>) -> Result<Self, ProjectError> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(ProjectError::EmptyReference);
        }
        let reference_path = Path::new(reference);
        if reference_path.is_absolute() {
            return if reference_path.is_dir() {
                Self::discover(reference_path)
            } else {
                Err(ProjectError::NotFound(reference.to_owned()))
            };
        }

        let mut candidates = BTreeSet::new();
        for root in roots {
            find_matches(&root, reference_path, &mut candidates)?;
        }
        let projects = candidates
            .into_iter()
            .map(|path| Self::discover(&path))
            .collect::<Result<Vec<_>, _>>()?;
        let projects: Vec<Project> =
            projects
                .into_iter()
                .fold(Vec::new(), |mut unique, project| {
                    if !unique.iter().any(|item| item.root == project.root) {
                        unique.push(project);
                    }
                    unique
                });
        match projects.as_slice() {
            [] => Err(ProjectError::NotFound(reference.to_owned())),
            [project] => Ok(project.clone()),
            _ => Err(ProjectError::Ambiguous {
                reference: reference.to_owned(),
                candidates: projects.into_iter().map(|project| project.root).collect(),
            }),
        }
    }
}

#[derive(Deserialize)]
struct PajConfig {
    #[serde(default)]
    projects: ProjectSettings,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectSettings {
    #[serde(default)]
    roots: Vec<PathBuf>,
}

fn project_search_roots() -> Result<Vec<PathBuf>, ProjectError> {
    let home = env::home_dir();
    let home_path = || home.as_deref().ok_or(ProjectError::MissingHome);
    let agent_dir = match env::var_os("PI_CODING_AGENT_DIR").filter(|value| !value.is_empty()) {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            match dir.strip_prefix("~") {
                Ok(tail) => home_path()?.join(tail),
                Err(_) => dir,
            }
        }
        None => home_path()?.join(".pi/agent"),
    };
    let path = agent_dir.join("paj.json");
    let configuration_error = |source| ProjectError::Configuration {
        path: path.clone(),
        source,
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(configuration_error(error)),
    };
    let config: PajConfig = serde_json::from_slice(&bytes)
        .map_err(|error| configuration_error(std::io::Error::from(error)))?;
    config
        .projects
        .roots
        .into_iter()
        .map(|root| {
            if root.as_os_str().as_encoded_bytes().iter().any(|byte| {
                matches!(byte, b'?' | b'[' | b']' | b'{' | b'}') || byte.is_ascii_control()
            }) {
                return Err(configuration_error(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "projects.roots only supports * and ** globs, without control characters",
                )));
            }
            if root.is_absolute() {
                Ok(root)
            } else if let Ok(tail) = root.strip_prefix("~") {
                Ok(home_path()?.join(tail))
            } else {
                Err(configuration_error(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "projects.roots entries must be absolute or start with ~/: {}",
                        root.display()
                    ),
                )))
            }
        })
        .collect()
}

fn find_matches(
    pattern: &Path,
    reference: &Path,
    found: &mut BTreeSet<PathBuf>,
) -> Result<(), ProjectError> {
    let mut parts: Vec<OsString> = Vec::new();
    for part in pattern.components() {
        match part {
            Component::Normal(value) => parts.push(value.to_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    let first_glob = parts
        .iter()
        .position(|part| part.as_encoded_bytes().contains(&b'*'))
        .unwrap_or(parts.len());
    let prefix = parts[..first_glob]
        .iter()
        .fold(PathBuf::from("/"), |path, part| path.join(part));
    let base = match prefix.canonicalize() {
        Ok(base) if base.is_dir() => base,
        Ok(_) => return Ok(()),
        Err(error) if unsearchable(&error) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut pending = vec![(base, first_glob)];
    let mut seen = BTreeSet::new();
    while let Some((directory, index)) = pending.pop() {
        if !seen.insert((directory.clone(), index)) {
            continue;
        }
        let Some(part) = parts.get(index) else {
            if directory.ends_with(reference) {
                found.insert(directory);
            }
            continue;
        };
        let recursive = part == "**";
        if recursive {
            pending.push((directory.clone(), index + 1));
        }
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if unsearchable(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if [".git", "node_modules", ".direnv", ".cache", "target"]
                .iter()
                .any(|pruned| name == *pruned)
                || !(recursive || component_matches(part, &name))
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            pending.push((entry.path(), if recursive { index } else { index + 1 }));
        }
    }
    Ok(())
}

fn unsearchable(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
    )
}

fn component_matches(pattern: &OsStr, name: &OsStr) -> bool {
    let pattern = pattern.as_encoded_bytes();
    let name = name.as_encoded_bytes();
    let (mut p, mut n) = (0, 0);
    let mut retry = None;
    while n < name.len() {
        if pattern.get(p) == Some(&b'*') {
            p += 1;
            retry = Some((p, n));
        } else if pattern.get(p) == Some(&name[n]) {
            p += 1;
            n += 1;
        } else if let Some((after_star, matched)) = retry {
            n = matched + 1;
            p = after_star;
            retry = Some((p, n));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let root = String::from_utf8(output.stdout).ok()?;
    PathBuf::from(root.trim()).canonicalize().ok()
}

#[derive(Debug, Error)]
pub enum ProjectError {
    #[error(
        "no project search roots configured; set projects.roots in paj.json or use an absolute path"
    )]
    NoSearchRoots,
    #[error("cannot resolve the home directory for Paj project settings")]
    MissingHome,
    #[error("cannot read project settings from {path}: {source}")]
    Configuration {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("project reference cannot be empty")]
    EmptyReference,
    #[error("no project exactly matches {0}")]
    NotFound(String),
    #[error("project reference {reference} is ambiguous; candidates: {candidates:?}")]
    Ambiguous {
        reference: String,
        candidates: Vec<PathBuf>,
    },
    #[error("failed to resolve project path {path}")]
    Canonicalize {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::Project;

    #[test]
    fn discover_uses_canonical_directory_outside_git_repository() {
        let directory = tempdir().expect("temporary directory should be created");

        let project = Project::discover(directory.path()).expect("project should be discovered");

        assert_eq!(
            project.root,
            directory
                .path()
                .canonicalize()
                .expect("temporary directory should resolve")
        );
    }

    #[test]
    fn discover_returns_stable_id_for_same_directory() {
        let directory = tempdir().expect("temporary directory should be created");
        let first =
            Project::discover(directory.path()).expect("first project should be discovered");

        let second =
            Project::discover(directory.path()).expect("second project should be discovered");

        assert_eq!(first.id, second.id);
    }

    #[test]
    fn resolve_finds_an_exact_nested_directory_name() {
        let directory = tempdir().expect("temporary directory should be created");
        let project = directory.path().join("teams/example");
        std::fs::create_dir_all(&project).expect("project should be created");

        let resolved = Project::resolve_in("example", vec![directory.path().join("**")])
            .expect("exact project should resolve");

        assert_eq!(
            resolved.root,
            project.canonicalize().expect("project should resolve")
        );
    }

    #[test]
    fn exact_and_wildcard_patterns_match_only_their_directory_levels() {
        let directory = tempdir().unwrap();
        let team = directory.path().join("team-a");
        let project = team.join("example");
        std::fs::create_dir_all(&project).unwrap();

        assert!(Project::resolve_in("example", vec![team.clone()]).is_err());
        assert_eq!(
            Project::resolve_in("team-a", vec![team.clone()])
                .unwrap()
                .root,
            team
        );
        assert!(Project::resolve_in("example", vec![directory.path().join("*")]).is_err());
        assert_eq!(
            Project::resolve_in("example", vec![directory.path().join("team-*/*")])
                .unwrap()
                .root,
            project
        );
        assert_eq!(
            Project::resolve_in("team-a", vec![team.join("**")])
                .unwrap()
                .root,
            team
        );
    }

    #[test]
    fn resolve_reports_ambiguous_exact_names() {
        let directory = tempdir().expect("temporary directory should be created");
        std::fs::create_dir_all(directory.path().join("one/example")).expect("first should exist");
        std::fs::create_dir_all(directory.path().join("two/example")).expect("second should exist");

        let result = Project::resolve_in("example", vec![directory.path().join("**")]);

        assert!(matches!(result, Err(super::ProjectError::Ambiguous { .. })));
    }

    #[test]
    fn resolve_deduplicates_overlapping_roots_and_prunes_dependencies() {
        let directory = tempdir().expect("temporary directory should be created");
        let project = directory.path().join("group/example");
        std::fs::create_dir_all(&project).expect("project should exist");
        std::fs::create_dir_all(directory.path().join("node_modules/example"))
            .expect("dependency should exist");

        let resolved = Project::resolve_in(
            "example",
            vec![
                directory.path().join("**"),
                directory.path().join("group/*"),
            ],
        )
        .expect("overlapping roots should deduplicate");

        assert_eq!(
            resolved.root,
            project.canonicalize().expect("project should resolve")
        );
    }

    #[test]
    fn a_qualified_reference_matches_the_path_suffix() {
        let directory = tempdir().expect("temporary directory should be created");
        let direct = directory.path().join("team/example");
        std::fs::create_dir_all(&direct).expect("direct project should exist");
        std::fs::create_dir_all(directory.path().join("other/example"))
            .expect("other project should exist");

        let resolved = Project::resolve_in("team/example", vec![directory.path().join("**")])
            .expect("direct suffix should resolve");

        assert_eq!(
            resolved.root,
            direct.canonicalize().expect("project should resolve")
        );
    }
}
