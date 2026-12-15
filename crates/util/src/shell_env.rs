use std::path::Path;

use anyhow::{Context as _, Result};
use collections::HashMap;
#[cfg(any(not(target_os = "android"), test))]
use serde::Deserialize;

use crate::shell::ShellKind;

#[cfg(any(not(target_os = "android"), test))]
fn parse_env_map_from_noisy_output(output: &str) -> Result<collections::HashMap<String, String>> {
    for (position, _) in output.match_indices('{') {
        let candidate = &output[position..];
        let mut deserializer = serde_json::Deserializer::from_str(candidate);
        if let Ok(env_map) = HashMap::<String, String>::deserialize(&mut deserializer) {
            return Ok(env_map);
        }
    }
    anyhow::bail!("Failed to find JSON in shell output: {output}")
}

/// The environment a hydrated profile adds on top of the bootstrap one.
///
/// `files/profile` is written while the app runs, after the app has already
/// read its environment, so a shell started before the next launch would
/// inherit the bootstrap's `PATH`, `SHELL` and trust anchors. Both the app
/// startup and every shell spawn ask this function, which looks at the disk at
/// call time, so the answer follows the profile.
///
/// The profile itself holds one flat `bin` of links into the package slots
/// under `files/s`, so the libraries, terminfo and certificates are read from
/// the slots rather than from the profile directory.
#[cfg(target_os = "android")]
pub struct AndroidProfileEnvironment {
    pub path_prefix: std::path::PathBuf,
    pub library_path: Option<String>,
    pub data_dirs: Option<String>,
    pub terminfo_dirs: Option<String>,
    pub shell: Option<std::path::PathBuf>,
    pub cert_file: Option<std::path::PathBuf>,
}

#[cfg(target_os = "android")]
pub fn android_profile_environment(files_dir: &Path) -> Option<AndroidProfileEnvironment> {
    let profile_dir = files_dir.join("profile");
    if !profile_dir.is_dir() {
        return None;
    }
    let bin_dir = profile_dir.join("bin");

    let mut library_dirs = Vec::new();
    let mut data_dirs = Vec::new();
    let mut terminfo_dirs = Vec::new();
    let mut cert_file = None;
    let slots_dir = files_dir.join("s");
    let slots = std::fs::read_dir(&slots_dir);
    match slots {
        Ok(slots) => {
            for slot in slots.flatten() {
                let slot_dir = slot.path();
                let library_dir = slot_dir.join("lib");
                if library_dir.is_dir() {
                    library_dirs.push(library_dir);
                }
                let share_dir = slot_dir.join("share");
                if share_dir.is_dir() {
                    let terminfo_dir = share_dir.join("terminfo");
                    if terminfo_dir.is_dir() {
                        terminfo_dirs.push(terminfo_dir);
                    }
                    data_dirs.push(share_dir);
                }
                // `openssl_probe` keeps `SSL_CERT_FILE` only while the file
                // exists and Android has no fallback bundle, so naming a
                // missing bundle would leave every TLS connection with no
                // roots; the first slot that ships one wins.
                let slot_cert = slot_dir.join("etc/tls/cert.pem");
                if cert_file.is_none() && slot_cert.is_file() {
                    cert_file = Some(slot_cert);
                }
            }
        }
        Err(error) => log::warn!(
            "suzuri: cannot list the package slots in {}: {error}",
            slots_dir.display()
        ),
    }

    // A profile holding only `bin/pkg` has no package in it yet, so it has no
    // bash and the bootstrap's stands in until it does.
    let profile_bash = bin_dir.join("bash");
    Some(AndroidProfileEnvironment {
        path_prefix: bin_dir,
        library_path: joined_paths(library_dirs),
        data_dirs: joined_paths(data_dirs),
        terminfo_dirs: joined_paths(terminfo_dirs),
        shell: profile_bash.is_file().then_some(profile_bash),
        cert_file,
    })
}

#[cfg(target_os = "android")]
fn joined_paths(paths: Vec<std::path::PathBuf>) -> Option<String> {
    (!paths.is_empty()).then(|| {
        paths
            .iter()
            .map(|path| path.to_string_lossy())
            .collect::<Vec<_>>()
            .join(":")
    })
}

pub fn print_env() {
    let env_vars: HashMap<String, String> = std::env::vars().collect();
    let json = serde_json::to_string_pretty(&env_vars).unwrap_or_else(|err| {
        eprintln!("Error serializing environment variables: {}", err);
        std::process::exit(1);
    });
    println!("{}", json);
}

/// Capture all environment variables from the login shell in the given directory.
pub async fn capture(
    shell_path: impl AsRef<Path>,
    args: &[String],
    directory: impl AsRef<Path>,
) -> Result<collections::HashMap<String, String>> {
    #[cfg(windows)]
    return capture_windows(shell_path.as_ref(), args, directory.as_ref()).await;
    #[cfg(unix)]
    return capture_unix(shell_path.as_ref(), args, directory.as_ref()).await;
}

#[cfg(any(target_os = "android", test))]
fn parse_nul_delimited_env_output(output: &[u8]) -> Result<collections::HashMap<String, String>> {
    let mut env_map = collections::HashMap::default();
    for entry in output.split(|&byte| byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(separator_index) = entry.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        if separator_index == 0 {
            continue;
        }
        let key = String::from_utf8_lossy(&entry[..separator_index]).into_owned();
        let value = String::from_utf8_lossy(&entry[separator_index + 1..]).into_owned();
        env_map.insert(key, value);
    }
    if env_map.is_empty() {
        anyhow::bail!("Failed to parse NUL-delimited environment variables from shell output")
    }
    Ok(env_map)
}

fn parse_env_output_with<T>(
    raw_output: T,
    parse: impl FnOnce(T) -> Result<collections::HashMap<String, String>>,
    status: &std::process::ExitStatus,
    successful_capture_warning: impl FnOnce() -> String,
    failed_capture_error: impl FnOnce() -> String,
) -> Result<collections::HashMap<String, String>> {
    match parse(raw_output) {
        Ok(env_map) => {
            if !status.success() {
                log::warn!("{}", successful_capture_warning());
            }
            Ok(env_map)
        }
        Err(parse_error) => {
            if !status.success() {
                anyhow::bail!(
                    "{}. Failed to deserialize environment variables: {parse_error}",
                    failed_capture_error(),
                );
            }

            anyhow::bail!("Failed to deserialize environment variables: {parse_error}");
        }
    }
}

/// Try to parse the environment output before checking the exit status.
/// The user's shell rc files may contain commands that fail (e.g. editor
/// integrations that call posix_spawnp outside a real PTY), causing a
/// non-zero exit status even though `zed --printenv` ran successfully and
/// produced valid output on its separate fd.
#[cfg(any(not(target_os = "android"), test))]
fn parse_env_output(
    env_output: &str,
    status: &std::process::ExitStatus,
    successful_capture_warning: impl FnOnce() -> String,
    failed_capture_error: impl FnOnce() -> String,
) -> Result<collections::HashMap<String, String>> {
    parse_env_output_with(
        env_output,
        parse_env_map_from_noisy_output,
        status,
        successful_capture_warning,
        failed_capture_error,
    )
}

#[cfg(unix)]
async fn capture_unix(
    shell_path: &Path,
    args: &[String],
    directory: &Path,
) -> Result<collections::HashMap<String, String>> {
    use std::os::unix::process::CommandExt;

    use crate::command::new_std_command;

    #[cfg(target_os = "android")]
    let effective_shell_path = if shell_path.exists() {
        shell_path
    } else {
        Path::new("/system/bin/sh")
    };
    #[cfg(not(target_os = "android"))]
    let effective_shell_path = shell_path;

    let shell_kind = ShellKind::new(effective_shell_path, false);
    #[cfg(not(target_os = "android"))]
    let quoted_zed_path = super::get_shell_safe_zed_path(shell_kind)?;

    let mut command_string = String::new();
    let mut command = new_std_command(effective_shell_path);
    command.args(args);
    let (fd_num, redir) = capture_output_redirection(shell_kind);

    match shell_kind {
        ShellKind::Csh | ShellKind::Tcsh => {
            // For csh/tcsh, login shell requires passing `-` as 0th argument (instead of `-l`)
            command.arg0("-");
        }
        ShellKind::Fish => {
            // in fish, asdf, direnv attach to the `fish_prompt` event
            command_string.push_str("emit fish_prompt;");
            command.arg("-l");
        }
        _ => {
            command.arg("-l");
        }
    }

    match shell_kind {
        // Nushell does not allow non-interactive login shells.
        // Instead of doing "-l -i -c '<command>'"
        // use "-l -e '<command>; exit'" instead
        ShellKind::Nushell => command.arg("-e"),
        _ => command.args(["-i", "-c"]),
    };

    // Prefix with "./" if the path starts with "-" to prevent cd from interpreting it as a flag
    let dir_str = directory.to_string_lossy();
    let dir_str = if dir_str.starts_with('-') {
        format!("./{dir_str}").into()
    } else {
        dir_str
    };
    let quoted_dir = shell_kind
        .try_quote(&dir_str)
        .context("unexpected null in directory name")?;

    // cd into the directory, triggering directory specific side-effects (asdf, direnv, etc)
    command_string.push_str(&format!("cd {};", quoted_dir));
    if let Some(prefix) = shell_kind.command_prefix() {
        command_string.push(prefix);
    }
    #[cfg(target_os = "android")]
    command_string.push_str(&format!("env -0 {redir}"));
    #[cfg(not(target_os = "android"))]
    command_string.push_str(&format!("{} --printenv {}", quoted_zed_path, redir));

    if let ShellKind::Nushell = shell_kind {
        command_string.push_str("; exit");
    }

    command.arg(&command_string);

    #[cfg(target_os = "android")]
    if let Some(profile) = std::env::var_os("AVM_PREFIX")
        .and_then(|prefix| android_profile_environment(Path::new(&prefix)))
        && let Some(library_path) = profile.library_path
    {
        // The packages keep the RUNPATH they were built with, and the isolated
        // layout leaves the libraries in the slots, so without this the shell
        // fails to link and the capture returns no variables at all.
        command.env("LD_LIBRARY_PATH", library_path);
    }

    super::set_pre_exec_to_start_new_session(&mut command);

    let (env_output, process_output) = spawn_and_read_fd(command, fd_num).await?;
    let warning = || {
        format!(
            "login shell exited with {} but environment was captured successfully. stderr: {:?}",
            process_output.status,
            String::from_utf8_lossy(&process_output.stderr),
        )
    };
    let failure = || {
        format!(
            "login shell exited with {}. stdout: {:?}, stderr: {:?}",
            process_output.status,
            String::from_utf8_lossy(&process_output.stdout),
            String::from_utf8_lossy(&process_output.stderr),
        )
    };

    #[cfg(target_os = "android")]
    return parse_env_output_with(
        env_output.as_slice(),
        parse_nul_delimited_env_output,
        &process_output.status,
        warning,
        failure,
    );

    #[cfg(not(target_os = "android"))]
    {
        let env_output = String::from_utf8_lossy(&env_output);
        parse_env_output(&env_output, &process_output.status, warning, failure)
    }
}

#[cfg(unix)]
fn capture_output_redirection(shell_kind: ShellKind) -> (std::os::fd::RawFd, String) {
    // In some shells, file descriptors greater than 2 cannot be used in interactive mode,
    // so file descriptor 0 (stdin) is used instead. This impacts zsh, old bash; perhaps others.
    // See: https://github.com/zed-industries/zed/pull/32136#issuecomment-2999645482
    const FD_STDIN: std::os::fd::RawFd = 0;
    const FD_STDOUT: std::os::fd::RawFd = 1;
    const FD_STDERR: std::os::fd::RawFd = 2;

    match shell_kind {
        ShellKind::Rc => (FD_STDIN, format!(">[1={FD_STDIN}]")), // `[1=0]`
        ShellKind::Nushell | ShellKind::Tcsh => (FD_STDOUT, "".to_string()),
        // xonsh doesn't support redirecting to stdin, and control sequences are printed to
        // stdout on startup
        ShellKind::Xonsh => (FD_STDERR, "o>e".to_string()),
        ShellKind::PowerShell | ShellKind::Pwsh => (FD_STDIN, format!("> /dev/fd/{FD_STDIN}")),
        _ => (FD_STDIN, format!(">&{FD_STDIN}")), // `>&0`
    }
}

#[cfg(unix)]
async fn spawn_and_read_fd(
    mut command: std::process::Command,
    child_fd: std::os::fd::RawFd,
) -> anyhow::Result<(Vec<u8>, std::process::Output)> {
    use command_fds::{CommandFdExt, FdMapping};
    use std::{io::Read, process::Stdio};

    let (mut reader, writer) = std::io::pipe()?;

    command.fd_mappings(vec![FdMapping {
        parent_fd: writer.into(),
        child_fd,
    }])?;

    let process = smol::process::Command::from(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut buffer = Vec::new();
    reader.read_to_end(&mut buffer)?;

    Ok((buffer, process.output().await?))
}

#[cfg(windows)]
async fn capture_windows(
    shell_path: &Path,
    args: &[String],
    directory: &Path,
) -> Result<collections::HashMap<String, String>> {
    use std::process::Stdio;

    let zed_path =
        std::env::current_exe().context("Failed to determine current zed executable path.")?;

    let shell_kind = ShellKind::new(shell_path, true);
    // Prefix with "./" if the path starts with "-" to prevent cd from interpreting it as a flag
    let directory_string = directory.display().to_string();
    let directory_string = if directory_string.starts_with('-') {
        format!("./{directory_string}")
    } else {
        directory_string
    };
    let zed_path_string = zed_path.display().to_string();
    let quote_for_shell = |value: &str| {
        shell_kind
            .try_quote(value)
            .map(|quoted| quoted.into_owned())
            .context("unexpected null in directory name")
    };
    let mut cmd = crate::command::new_command(shell_path);
    cmd.args(args);
    let quoted_directory = quote_for_shell(&directory_string)?;
    let quoted_zed_path = quote_for_shell(&zed_path_string)?;
    let cmd = match shell_kind {
        ShellKind::Csh
        | ShellKind::Tcsh
        | ShellKind::Rc
        | ShellKind::Fish
        | ShellKind::Xonsh
        | ShellKind::Posix => cmd.args([
            "-l",
            "-i",
            "-c",
            &format!("cd {}; {} --printenv", quoted_directory, quoted_zed_path),
        ]),
        ShellKind::PowerShell | ShellKind::Pwsh => cmd.args([
            "-NonInteractive",
            "-NoProfile",
            "-Command",
            &format!(
                "Set-Location {}; & {} --printenv",
                quoted_directory, quoted_zed_path
            ),
        ]),
        ShellKind::Elvish => cmd.args([
            "-c",
            &format!("cd {}; {} --printenv", quoted_directory, quoted_zed_path),
        ]),
        ShellKind::Nushell => {
            let zed_command = shell_kind
                .prepend_command_prefix(&quoted_zed_path)
                .into_owned();
            cmd.args([
                "-c",
                &format!("cd {}; {} --printenv", quoted_directory, zed_command),
            ])
        }
        ShellKind::Cmd => {
            let dir = directory_string.trim_end_matches('\\');
            cmd.args(["/d", "/c", "cd", dir, "&&", &zed_path_string, "--printenv"])
        }
    }
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let output = cmd
        .output()
        .await
        .with_context(|| format!("command {cmd:?}"))?;
    let env_output = String::from_utf8_lossy(&output.stdout);

    parse_env_output(
        &env_output,
        &output.status,
        || {
            format!(
                "Command {cmd:?} exited with {} but environment was captured successfully. stderr: {:?}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
            )
        },
        || {
            format!(
                "Command {cmd:?} failed with {}. stdout: {:?}, stderr: {:?}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use std::process::ExitStatus;

    use super::*;
    use crate::path;

    #[cfg(unix)]
    fn exit_status(code: i32) -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;

        ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn exit_status(code: u32) -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;

        ExitStatus::from_raw(code)
    }

    #[cfg(unix)]
    #[test]
    fn capture_powershell_environment_without_startup_output() -> Result<()> {
        for shell in ["pwsh", "powershell"] {
            let (descriptor, redirection) =
                capture_output_redirection(ShellKind::new(shell, false));
            if let Ok(shell_path) = which::which(shell) {
                let directory = tempfile::tempdir()?;
                let script =
                    format!("Write-Output '{{}}'; /bin/echo '{{\"PROBE\":\"ok\"}}' {redirection}");
                let mut command = crate::command::new_std_command(shell_path);
                command
                    .args(["-NoProfile", "-l", "-i", "-c", &script])
                    .current_dir(directory.path());
                let (output, process_output) =
                    smol::block_on(spawn_and_read_fd(command, descriptor))?;
                assert!(process_output.status.success(), "{process_output:?}");
                assert_eq!(output, b"{\"PROBE\":\"ok\"}\n");
                assert_eq!(process_output.stdout, b"{}\n");
                assert!(!directory.path().join("0").exists());
            }
            assert_eq!((descriptor, redirection), (0, String::from("> /dev/fd/0")));
        }
        Ok(())
    }

    #[test]
    fn parse_env_output_accepts_valid_env_when_shell_exits_nonzero() {
        let env_json = serde_json::json!({
            "PATH": path!("/usr/bin"),
            "SHELL": path!("/bin/zsh"),
        });
        let env_output = format!("shell startup noise\n{env_json}\nshell shutdown noise");

        let env_map = parse_env_output(
            &env_output,
            &exit_status(1),
            || "shell exited with 1 but environment was captured successfully".to_string(),
            || panic!("failed capture error should not be evaluated for valid environment output"),
        )
        .expect("valid environment output should be returned despite non-zero shell exit");
        assert_eq!(
            env_map.get("PATH").map(String::as_str),
            Some(path!("/usr/bin"))
        );
        assert_eq!(
            env_map.get("SHELL").map(String::as_str),
            Some(path!("/bin/zsh"))
        );
    }

    #[test]
    fn parse_nul_delimited_env_output_parses_values_with_equals_and_newlines() {
        let raw = b"PATH=/usr/bin:/bin\0MULTI=line1\nline2=val\0EMPTY=\0=ignored\0MALFORMED\0";
        let env_map = parse_nul_delimited_env_output(raw).expect("valid NUL-delimited env");
        assert_eq!(env_map.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
        assert_eq!(
            env_map.get("MULTI").map(String::as_str),
            Some("line1\nline2=val")
        );
        assert_eq!(env_map.get("EMPTY").map(String::as_str), Some(""));
        assert!(!env_map.contains_key(""));
        assert!(!env_map.contains_key("MALFORMED"));
    }

    #[test]
    fn parse_nul_delimited_env_output_rejects_empty_or_malformed_output() {
        assert!(parse_nul_delimited_env_output(b"").is_err());
        assert!(parse_nul_delimited_env_output(b"\0\0NO_EQUALS\0=missing_key\0").is_err());
    }
}
