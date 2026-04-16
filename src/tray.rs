use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};

use anyhow::Result;
use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};

use crate::scene::WeCandidate;

#[derive(Debug, Clone)]
pub enum TrayCommand {
    SetWeProject(PathBuf),
    TogglePause(bool),
    ToggleMute(bool),
    TogglePauseWhenFullscreen(bool),
    TakeScreenshot,
    Quit,
}

pub struct TrayRuntime {
    pub receiver: Receiver<TrayCommand>,
}

impl TrayRuntime {
    pub fn spawn(initial: TrayInitialState) -> Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let service = ksni::TrayService::new(WallpaperTray::new(sender, initial));
        service.spawn();
        Ok(Self { receiver })
    }
}

#[derive(Debug, Clone)]
pub struct TrayInitialState {
    pub paused: bool,
    pub muted: bool,
    pub pause_when_fullscreen: bool,
    pub we_projects: Vec<WeCandidate>,
}

struct WallpaperTray {
    sender: Sender<TrayCommand>,
    paused: bool,
    muted: bool,
    pause_when_fullscreen: bool,
    we_projects: Vec<WeCandidate>,
}

impl WallpaperTray {
    fn new(sender: Sender<TrayCommand>, initial: TrayInitialState) -> Self {
        Self {
            sender,
            paused: initial.paused,
            muted: initial.muted,
            pause_when_fullscreen: initial.pause_when_fullscreen,
            we_projects: initial.we_projects,
        }
    }

    fn send(&self, command: TrayCommand) {
        let _ = self.sender.send(command);
    }
}

impl ksni::Tray for WallpaperTray {
    fn icon_name(&self) -> String {
        "preferences-desktop-wallpaper".into()
    }

    fn id(&self) -> String {
        env!("CARGO_PKG_NAME").into()
    }

    fn title(&self) -> String {
        "Wallpaper Engine".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            icon_name: self.icon_name(),
            title: "Wallpaper Engine".into(),
            description: if self.paused {
                "Live wallpapers paused".into()
            } else {
                "Live wallpapers running".into()
            },
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.paused = !self.paused;
        self.send(TrayCommand::TogglePause(self.paused));
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        vec![
            SubMenu {
                label: "Change Wallpaper".into(),
                icon_name: "preferences-desktop-wallpaper".into(),
                submenu: self
                    .we_projects
                    .iter()
                    .map(we_project_item)
                    .collect(),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Browse Workshop".into(),
                icon_name: "applications-internet".into(),
                activate: Box::new(|_| {
                    open_external("https://steamcommunity.com/app/431960/workshop/");
                }),
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Settings".into(),
                icon_name: "preferences-system".into(),
                submenu: vec![
                    CheckmarkItem {
                        label: "Pause While Playing Games".into(),
                        checked: self.pause_when_fullscreen,
                        activate: Box::new(|this: &mut WallpaperTray| {
                            this.pause_when_fullscreen = !this.pause_when_fullscreen;
                            this.send(TrayCommand::TogglePauseWhenFullscreen(
                                this.pause_when_fullscreen,
                            ));
                        }),
                        ..Default::default()
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Support & FAQ".into(),
                icon_name: "help-browser".into(),
                activate: Box::new(|_| {
                    open_external("https://help.wallpaperengine.io/");
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Take Screenshot".into(),
                icon_name: "camera-photo".into(),
                activate: Box::new(|this: &mut WallpaperTray| {
                    this.send(TrayCommand::TakeScreenshot);
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Mute".into(),
                icon_name: "audio-volume-muted".into(),
                checked: self.muted,
                activate: Box::new(|this: &mut WallpaperTray| {
                    this.muted = !this.muted;
                    this.send(TrayCommand::ToggleMute(this.muted));
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Pause".into(),
                icon_name: "media-playback-pause".into(),
                checked: self.paused,
                activate: Box::new(|this: &mut WallpaperTray| {
                    this.paused = !this.paused;
                    this.send(TrayCommand::TogglePause(this.paused));
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|this: &mut WallpaperTray| {
                    this.send(TrayCommand::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

fn we_project_item(candidate: &WeCandidate) -> ksni::MenuItem<WallpaperTray> {
    let label = candidate.title.clone();
    let project_path = candidate.project_path.clone();
    StandardItem {
        label,
        activate: Box::new(move |this: &mut WallpaperTray| {
            this.send(TrayCommand::SetWeProject(project_path.clone()));
        }),
        ..Default::default()
    }
    .into()
}

fn open_external(url: &str) {
    let _ = Command::new("xdg-open").arg(url).spawn();
}
