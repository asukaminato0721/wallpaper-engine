mod app;
mod scene;
mod tray;

use anyhow::Result;
use clap::Parser;

use app::App;
use scene::{Cli, Command};

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::NewScene(args)) => scene::write_scene_template(&args),
        None => {
            let scene = scene::SceneRuntime::from_run_args(&cli.run)?;
            let mut app = App::new(scene)?;
            app.run()
        }
    }
}
