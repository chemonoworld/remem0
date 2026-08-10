use std::{path::Path, process::Command};

const REPOSITORY_OVERRIDE_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NAMESPACE",
    "GIT_REPLACE_REF_BASE",
];

pub fn in_repository(root: &Path) -> Command {
    let mut command = Command::new("git");
    for name in REPOSITORY_OVERRIDE_ENV {
        command.env_remove(name);
    }
    command.arg("--no-replace-objects").arg("-C").arg(root);
    command
}
