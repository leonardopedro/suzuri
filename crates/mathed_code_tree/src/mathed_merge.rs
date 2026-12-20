//! `mathed-merge` — git merge driver for Phase 2 vault sidecars.
//!
//! Usage: `mathed-merge <base> <ours> <theirs> [relative_path]`
//!
//! Configure git with:
//! `git config merge.suzuri.driver "mathed-merge %O %A %B %P"`
//! and `.suzuri/** merge=suzuri` in `.gitattributes`. The merged text is
//! written to `<ours>` and its Loro snapshot is saved next to the vault when
//! `relative_path` is given. A non-zero exit tells git to keep conflict
//! markers, which happens only on I/O or snapshot errors.

use std::path::Path;

use mathed_code_tree::{merge_three_way, save_vault_sidecar, vault_sidecar_path};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.len() < 3 || arguments.len() > 4 {
        eprintln!("usage: mathed-merge <base> <ours> <theirs> [relative_path]");
        std::process::exit(2);
    }
    let base_path = Path::new(&arguments[0]);
    let ours_path = Path::new(&arguments[1]);
    let theirs_path = Path::new(&arguments[2]);
    let relative_path = arguments.get(3).map(Path::new);

    if let Err(message) = run(base_path, ours_path, theirs_path, relative_path) {
        eprintln!("mathed-merge: {message}");
        std::process::exit(1);
    }
}

fn run(
    base_path: &Path,
    ours_path: &Path,
    theirs_path: &Path,
    relative_path: Option<&Path>,
) -> Result<(), String> {
    let base = read_text(base_path)?;
    let ours = read_text(ours_path)?;
    let theirs = read_text(theirs_path)?;
    let merged = merge_three_way(&base, &ours, &theirs)
        .map_err(|error| format!("merge failed: {error}"))?;
    let merged_text = merged.text().to_owned();
    std::fs::write(ours_path, merged_text)
        .map_err(|error| format!("{}: {error}", ours_path.display()))?;
    if let Some(relative) = relative_path {
        // Git runs merge drivers from the worktree root, so `.suzuri` is here.
        let vault_root = std::env::current_dir()
            .map_err(|error| format!("could not read the current directory: {error}"))?;
        let sidecar = vault_sidecar_path(&vault_root, relative);
        save_vault_sidecar(&vault_root, relative, &merged).map_err(|error| {
            format!("could not save sidecar {}: {error}", sidecar.display())
        })?;
    }
    Ok(())
}

fn read_text(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
}
