use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Args;

use crate::{
    dropbox::Dropbox,
    model::{State, Target},
    ui,
    watch::Watcher,
};

#[derive(Debug, Args)]
pub struct WatchArgs {
    /// Folder to watch (rules from parent folders up to the Dropbox root also apply)
    #[arg(default_value = ".")]
    path: PathBuf,
}

pub fn run(args: WatchArgs) -> Result<()> {
    let mut dropbox = Dropbox::discover(false);
    let target = Target::resolve(&args.path, &mut dropbox)?;
    if !target.kind.is_dir() {
        bail!("{} is not a folder", ui::tilde(&target.path));
    }
    match &target.state {
        State::Ignored(_) | State::InsideIgnored(_) => bail!(
            "{} is not synced by Dropbox, nothing to watch",
            ui::tilde(&target.path)
        ),
        State::Outside => ui::warn(format!(
            "{} is not inside a Dropbox folder; ignore attributes will have no effect",
            ui::tilde(&target.path)
        )),
        _ => {}
    }

    let mut watcher = Watcher::new(
        target.path.clone(),
        target.dropbox_root.clone().unwrap_or(target.path.clone()),
    )?;
    println!(
        "{} {}  {}",
        ui::bold("Watching"),
        ui::tilde(&target.path),
        ui::dim(ui::plural(watcher.folders() as u64, "folder", "folders"))
    );
    loop {
        watcher.step(None)?;
    }
}
