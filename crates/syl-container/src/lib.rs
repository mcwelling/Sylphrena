//! Syl's containers: [urithiru] with Syl's profile.
//!
//! Urithiru owns the container lifecycle and command execution. What is
//! Syl's lives here: the container names, the image Syl's tools are baked
//! into, the read-only `.syl` mount, and the SSH and git setup.
use std::path::Path;

pub use urithiru::*;

/// Containers are named `syl-agent-<hash>`.
pub const NAME_PREFIX: &str = "syl-agent";
/// Repository Syl's image is tagged in: `syl-agent-ready:<hash of its inputs>`.
pub const IMAGE_REPO: &str = "syl-agent-ready";
/// Container name used by Syl versions before per-project names existed.
pub const LEGACY_CONTAINER_NAME: &str = "syl-agent";
/// Label recording the options a container was started with.
const OPTIONS_LABEL: &str = "syl.options";

/// Syl's container name for a project.
pub fn name_for(project_dir: &Path) -> String {
    urithiru::name_for(NAME_PREFIX, project_dir)
}

/// The container for `project_dir`, with Syl's profile.
pub fn for_project(project_dir: &Path) -> Container {
    for_project_with(project_dir, &ProjectSettings::default())
}

/// What a project's own config adds to Syl's profile.
#[derive(Debug, Clone, Default)]
pub struct ProjectSettings {
    /// Debian packages, installed as one image layer on top.
    pub packages: Vec<String>,
    /// The project's devcontainer.json.
    pub devcontainer: Option<devcontainer::Devcontainer>,
    /// Whether its scripts are trusted.
    pub devcontainer_trusted: bool,
}

/// The container for `project_dir`, with Syl's profile plus what the
/// project's config adds.
pub fn for_project_with(project_dir: &Path, settings: &ProjectSettings) -> Container {
    let dir = project_dir.canonicalize().unwrap_or_else(|_| project_dir.to_path_buf());
    let mut p = profile(&dir);
    p.packages = settings.packages.clone();
    p.devcontainer = settings.devcontainer.clone();
    p.devcontainer_trusted = settings.devcontainer_trusted;
    Container::new(&dir, p)
}

/// Syl's profile for a (canonical) project directory.
pub fn profile(project_dir: &Path) -> Profile {
    let state_dir = project_dir.join(".syl");
    let mut p = Profile::new(NAME_PREFIX, state_dir.join("container-ready"));
    p.image_repo = IMAGE_REPO.to_string();
    p.options_label = OPTIONS_LABEL.to_string();
    p.legacy_name = Some(LEGACY_CONTAINER_NAME.to_string());
    p.setup = Some(SETUP_TOOLS_CMD.to_string());
    // Rust lives outside /root, so any user can run and update it.
    p.env.extend(["CARGO_HOME=/usr/local/cargo".into(), "RUSTUP_HOME=/usr/local/rustup".into()]);
    // .syl/ is mounted read-only over the workspace copy so code running
    // in the container can't rewrite Syl's memory (injected into the
    // system prompt), workflows (run as commands), session or log.
    p.mounts.push(Mount::read_only(&state_dir, format!("{WORKDIR}/.syl")));

    let home = std::env::var("HOME").unwrap_or_default();
    let ssh_dir = Path::new(&home).join(".ssh");
    if !home.is_empty() && ssh_dir.exists() {
        if let Some(mount) = ssh_mount(&ssh_dir, &name_for(project_dir)) {
            p.mounts.push(mount);
            p.after_start.push(SSH_SETUP_CMD.to_string());
        }
    }
    // The host's git identity.
    for key in ["user.name", "user.email"] {
        let value = urithiru::spawn::close_inherited(&mut std::process::Command::new("git"))
            .args(["config", "--global", key])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if !value.is_empty() {
            p.after_start.push(format!("git config --global {key} {}", shell_quote(&value)));
        }
    }
    p
}

/// Where the host's `~/.ssh` is mounted, read-only.
const HOST_SSH_DIR: &str = "/run/host-ssh";

/// How the host's `~/.ssh` gets into the container. Normally it is mounted
/// as it is. On a host enforcing SELinux the container can't read it, and
/// relabelling it would change the label the host's own ssh relies on, so a
/// copy is made in `$XDG_RUNTIME_DIR` (memory-backed, private to the user)
/// and that copy is mounted with a label private to the container. `None`
/// when no copy can be made.
fn ssh_mount(ssh_dir: &Path, container: &str) -> Option<Mount> {
    if !urithiru::selinux_enforcing() {
        return Some(Mount::read_only(ssh_dir, HOST_SSH_DIR));
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let copy = Path::new(&runtime).join("syl").join("ssh").join(container);
    copy_private_tree(ssh_dir, &copy).ok()?;
    Some(Mount::read_only(copy, HOST_SSH_DIR).relabel(Relabel::Private))
}

/// Copy the regular files and directories under `src` to a fresh `dst`,
/// readable only by the user. Sockets (ssh's control masters) and other
/// special files are skipped; symlinks are followed.
fn copy_private_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let _ = std::fs::remove_dir_all(dst);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dst)?;
    std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o700))?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let Ok(meta) = std::fs::metadata(entry.path()) else { continue };
        let to = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_private_tree(&entry.path(), &to)?;
        } else if meta.is_file() {
            std::fs::copy(entry.path(), &to)?;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

/// Copies the read-only SSH keys into the user's own `~/.ssh` (ssh refuses
/// keys it doesn't own, and the mount keeps the host's owner), whichever
/// user commands run as.
const SSH_SETUP_CMD: &str = "bash -c '\
    mkdir -p \"$HOME/.ssh\" \
    && cp -r /run/host-ssh/. \"$HOME/.ssh/\" 2>/dev/null; \
    chmod 700 \"$HOME/.ssh\" \
    && find \"$HOME/.ssh\" -type f -exec chmod 600 {} \\; \
    && find \"$HOME/.ssh\" -name \"*.pub\" -exec chmod 644 {} \\; ; \
    ssh-keyscan -H github.com >> \"$HOME/.ssh/known_hosts\" 2>/dev/null; \
    true\
'";

/// Syl's tools, on top of Urithiru's base (which has git, curl,
/// build-essential, pkg-config, python3, ssh, xz, unzip and mise). Built once
/// into Syl's image, tagged by a hash of this command.
const SETUP_TOOLS_CMD: &str = concat!(
    "apt-get update -qq && ",
    "apt-get install -y --no-install-recommends ",
    "perl jq poppler-utils chafa python3-pil ripgrep wget libssl-dev file less && ",
    // timg is arch-specific — install best-effort so it never blocks the chain
    "apt-get install -y timg 2>/dev/null || echo 'timg not available in repos, skipping' && ",
    // yq, for this machine's architecture (amd64 or arm64)
    "wget -qO /usr/local/bin/yq https://github.com/mikefarah/yq/releases/latest/download/yq_linux_$(dpkg --print-architecture) && ",
    "chmod +x /usr/local/bin/yq && ",
    // Rust toolchain via rustup, outside /root and writable by any user, so
    // it works whether commands run as root or as the host user. The
    // profile sets the same CARGO_HOME and RUSTUP_HOME for commands.
    "export CARGO_HOME=/usr/local/cargo RUSTUP_HOME=/usr/local/rustup && ",
    "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --default-toolchain stable --profile minimal && ",
    "chmod -R a+rwX /usr/local/cargo /usr/local/rustup && ",
    // Symlink into /usr/local/bin so non-login bash shells find cargo/rustc
    "ln -sf /usr/local/cargo/bin/cargo /usr/local/bin/cargo && ",
    "ln -sf /usr/local/cargo/bin/rustc /usr/local/bin/rustc && ",
    "ln -sf /usr/local/cargo/bin/rustup /usr/local/bin/rustup && ",
    "rm -rf /var/lib/apt/lists/*"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_names_existing_containers_have() {
        let p = profile(Path::new("/Users/me/code/a"));
        assert_eq!(p.name_prefix, "syl-agent");
        assert_eq!(p.image_repo, "syl-agent-ready");
        assert_eq!(p.base_image, None);
        assert_eq!(p.options_label, "syl.options");
        assert_eq!(p.marker, Path::new("/Users/me/code/a/.syl/container-ready"));
        assert_eq!(p.legacy_name.as_deref(), Some("syl-agent"));
        assert_eq!(p.mounts[0], Mount::read_only("/Users/me/code/a/.syl", "/workspace/.syl"));
    }

    #[test]
    fn yq_matches_the_machine() {
        assert!(SETUP_TOOLS_CMD.contains("yq_linux_$(dpkg --print-architecture)"));
        assert!(!SETUP_TOOLS_CMD.contains("amd64"));
    }

    #[test]
    fn nothing_depends_on_running_as_root() {
        assert!(!SETUP_TOOLS_CMD.contains("/root"), "tools must be usable by the host user");
        assert!(!SSH_SETUP_CMD.contains("/root") && !SSH_SETUP_CMD.contains("/usr/local/bin"));
        let p = profile(Path::new("/Users/me/code/a"));
        assert!(p.env.contains(&"CARGO_HOME=/usr/local/cargo".to_string()));
        assert!(p.mounts.iter().all(|m| !m.container.starts_with("/root")));
    }

    #[test]
    fn the_ssh_copy_is_private_and_skips_sockets() {
        use std::os::unix::fs::PermissionsExt;
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("id_ed25519"), "key").unwrap();
        std::fs::create_dir(src.path().join("config.d")).unwrap();
        std::fs::write(src.path().join("config.d/work"), "Host w").unwrap();
        let _sock = std::os::unix::net::UnixListener::bind(src.path().join("cm-socket")).unwrap();
        let out = tempfile::tempdir().unwrap();
        let dst = out.path().join("copy");
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(dst.join("stale"), "old").unwrap();
        copy_private_tree(src.path(), &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("id_ed25519")).unwrap(), "key");
        assert_eq!(std::fs::read_to_string(dst.join("config.d/work")).unwrap(), "Host w");
        assert!(!dst.join("cm-socket").exists());
        assert!(!dst.join("stale").exists(), "a fresh copy each time");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dst), 0o700);
        assert_eq!(mode(&dst.join("id_ed25519")), 0o600);
    }
}
