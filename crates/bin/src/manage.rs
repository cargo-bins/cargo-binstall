//! `--self-install`, `--list` and `--prune`: what works on the records of installed crates
//! without installing any.

use std::{env, path::PathBuf};

use binstalk::{
    TARGET,
    errors::{IoResultExt, Result},
    fs::NativeFs,
};
use binstalk_manifests::{
    crate_info::{CrateInfo, CrateSource},
    crates_manifests::{InstalledCrates, Manifests},
    old_bins::{Installed, remove_old_bins},
};
use binstalk_types::fs::WriteDir;
use compact_str::{CompactString, format_compact};
use itertools::{Itertools, repeat_n};
use terminal_size::{Width, terminal_size};

use crate::{
    args::Args,
    entry::{binstall_version, open_manifests},
    initialise::Init,
    ui::TimeInPrompts,
};

pub fn self_install(mut args: Args) -> Result<()> {
    let fs = &NativeFs::default();
    let Init {
        install_path,
        manifests_root,
        ..
    } = crate::initialise::initialise(fs, &mut args, &TimeInPrompts::default())?;

    let install_dir = fs.write_dir(&install_path);
    install_dir.create_dir_all(&install_path).or_raise_io()?;
    let manifests = open_manifests(manifests_root.map(|root| fs.write_dir(root)).as_ref())?;

    // `cargo uninstall` fails with "corrupt metadata" if a recorded binary does not
    // exist, so record the file name as written: with `.exe` on Windows.
    const BIN_FILE_NAME: &str = if cfg!(windows) {
        "cargo-binstall.exe"
    } else {
        "cargo-binstall"
    };
    let dest = install_path.join(BIN_FILE_NAME);

    let current_exe = env::current_exe().or_raise_io()?;
    install_dir.move_file(&current_exe, &dest).or_raise_io()?;

    if let Some(manifests) = manifests {
        let mut installed = [Installed {
            info: CrateInfo {
                name: CompactString::const_new("cargo-binstall"),
                version_req: CompactString::const_new("*"),
                current_version: binstall_version(),
                source: CrateSource::cratesio_registry(),
                target: CompactString::const_new(TARGET),
                bins: vec![CompactString::const_new(BIN_FILE_NAME)],
                pkg_url_hint: None,
            },
            all_names: vec![CompactString::const_new("cargo-binstall")],
        }];
        remove_old_bins(fs, &install_dir, &manifests, &mut installed);
        manifests.update(installed.map(|krate| krate.info).into())?;
    }

    Ok(())
}

fn print_divider(width: usize) {
    println!("{}", repeat_n("-", width).format(""));
}

/// `None`, after saying so, if installs aren't tracked.
fn tracked_manifests_root(fs: &NativeFs, args: &mut Args) -> Result<Option<PathBuf>> {
    let Init { manifests_root, .. } =
        crate::initialise::initialise(fs, args, &TimeInPrompts::default())?;

    if manifests_root.is_none() {
        if args.json_output {
            println!("{}", serde_json::json!({ "message": "disabled" }));
        } else {
            println!("Installation tracking is disabled or using custom install path.");
        }
    }

    Ok(manifests_root)
}

pub fn list_crates(mut args: Args) -> Result<()> {
    let fs = &NativeFs::default();
    let Some(manifests_root) = tracked_manifests_root(fs, &mut args)? else {
        return Ok(());
    };

    let crates = InstalledCrates::load(fs, &manifests_root)?.list_crates();

    if args.json_output {
        let json_str = serde_json::to_string_pretty(&crates)?;
        println!("{json_str}");
        return Ok(());
    }

    if crates.is_empty() {
        println!("No installed crates found.");
        return Ok(());
    }

    let term_width = terminal_size().map(|(Width(w), _)| w as usize);
    let is_narrow = term_width.is_some_and(|w| w < 67);
    let divider_width = term_width.map_or(67, |w| w.min(67));
    let divide_output = || print_divider(divider_width);

    if is_narrow {
        divide_output();
    } else {
        println!(
            "{:<20} {:<12} {:<14} {:<18}",
            "Package", "Cargo Ver", "Binstall Ver", "Method"
        );
        divide_output();
    }

    let mut binstall_count = 0;
    let mut install_count = 0;
    let mut local_count = 0;
    let mut git_count = 0;
    let mut drifted_count = 0;

    for info in &crates {
        let method_str = match &info.method {
            binstalk_manifests::crates_manifests::InstalledMethod::Binstall => {
                binstall_count += 1;
                CompactString::const_new("cargo binstall")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::CargoInstall => {
                install_count += 1;
                CompactString::const_new("cargo install")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::LocalPath => {
                local_count += 1;
                CompactString::const_new("local path")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::Git => {
                git_count += 1;
                CompactString::const_new("git")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::Drifted {
                binstall_version,
                cargo_version,
            } => {
                drifted_count += 1;
                format_compact!("drifted ({binstall_version}->{cargo_version})")
            }
        };

        if is_narrow {
            println!("{} v{} [{method_str}]", info.name, info.cargo_version);
        } else {
            let binstall_ver_str = match &info.binstall_version {
                Some(v) => format_compact!("{v}"),
                None => CompactString::const_new("-"),
            };

            println!(
                "{:<20} {:<12} {binstall_ver_str:<14} {method_str:<18}",
                info.name, info.cargo_version,
            );
        }
    }

    divide_output();
    println!(
        "Total: {} | Binstall: {binstall_count} | Source: {install_count}{}Local: {local_count} | Git: {git_count} | Drifted: {drifted_count}",
        crates.len(),
        if is_narrow { "\n" } else { " | " },
    );

    Ok(())
}

pub fn prune_crates(mut args: Args) -> Result<()> {
    let fs = &NativeFs::default();
    let Some(manifests_root) = tracked_manifests_root(fs, &mut args)? else {
        return Ok(());
    };

    let pruned = Manifests::open_exclusive(&fs.write_dir(manifests_root))?.prune_stale()?;

    if args.json_output {
        let json_str = serde_json::to_string_pretty(&serde_json::json!({
            "pruned": pruned,
        }))?;
        println!("{json_str}");
        return Ok(());
    }

    if pruned.is_empty() {
        println!("Everything is clean. No stale binstall records found.");
    } else {
        for name in &pruned {
            println!("Pruned stale record: {name}");
        }
        println!(
            "\nSuccessfully pruned {} stale binstall record(s).",
            pruned.len()
        );
    }

    Ok(())
}
