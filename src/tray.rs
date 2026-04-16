use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};

use anyhow::Result;
use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};

use crate::scene::{NewSceneArgs, Preset, TemplateKind, write_scene_template};

#[derive(Debug, Clone)]
pub enum TrayCommand {
    SetPreset(Preset),
    SetScreensaver(Option<Preset>),
    TogglePause(bool),
    ToggleMute(bool),
    ToggleInteractive(bool),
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
    pub interactive: bool,
    pub pause_when_fullscreen: bool,
    pub current_preset: Option<Preset>,
    pub idle_preset: Option<Preset>,
}

struct WallpaperTray {
    sender: Sender<TrayCommand>,
    paused: bool,
    muted: bool,
    interactive: bool,
    pause_when_fullscreen: bool,
    current_preset: Option<Preset>,
    idle_preset: Option<Preset>,
}

impl WallpaperTray {
    fn new(sender: Sender<TrayCommand>, initial: TrayInitialState) -> Self {
        Self {
            sender,
            paused: initial.paused,
            muted: initial.muted,
            interactive: initial.interactive,
            pause_when_fullscreen: initial.pause_when_fullscreen,
            current_preset: initial.current_preset,
            idle_preset: initial.idle_preset,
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
                submenu: vec![
                    SubMenu {
                        label: "Recent Wallpapers".into(),
                        submenu: vec![
                            preset_item(Preset::Aurora, self.current_preset),
                            preset_item(Preset::Plasma, self.current_preset),
                            preset_item(Preset::Ripple, self.current_preset),
                        ],
                        ..Default::default()
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Change Screensaver".into(),
                icon_name: "preferences-desktop-screensaver".into(),
                submenu: vec![
                    screensaver_item("Disabled", None, self.idle_preset),
                    screensaver_item("Aurora", Some(Preset::Aurora), self.idle_preset),
                    screensaver_item("Plasma", Some(Preset::Plasma), self.idle_preset),
                    screensaver_item("Ripple", Some(Preset::Ripple), self.idle_preset),
                ],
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
            StandardItem {
                label: "Create Wallpaper".into(),
                icon_name: "document-new".into(),
                activate: Box::new(|_| {
                    create_template_file();
                }),
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Settings".into(),
                icon_name: "preferences-system".into(),
                submenu: vec![
                    CheckmarkItem {
                        label: "Interactive Wallpapers".into(),
                        checked: self.interactive,
                        activate: Box::new(|this: &mut WallpaperTray| {
                            this.interactive = !this.interactive;
                            this.send(TrayCommand::ToggleInteractive(this.interactive));
                        }),
                        ..Default::default()
                    }
                    .into(),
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

fn preset_item(preset: Preset, current: Option<Preset>) -> ksni::MenuItem<WallpaperTray> {
    let label = match preset {
        Preset::Aurora => "Aurora",
        Preset::Plasma => "Plasma",
        Preset::Ripple => "Ripple",
    };
    let active = current == Some(preset);
    CheckmarkItem {
        label: label.into(),
        checked: active,
        activate: Box::new(move |this: &mut WallpaperTray| {
            this.current_preset = Some(preset);
            this.send(TrayCommand::SetPreset(preset));
        }),
        ..Default::default()
    }
    .into()
}

fn screensaver_item(
    label: &str,
    preset: Option<Preset>,
    current: Option<Preset>,
) -> ksni::MenuItem<WallpaperTray> {
    let active = preset == current;
    let label = label.to_string();
    CheckmarkItem {
        label,
        checked: active,
        activate: Box::new(move |this: &mut WallpaperTray| {
            this.idle_preset = preset;
            this.send(TrayCommand::SetScreensaver(preset));
        }),
        ..Default::default()
    }
    .into()
}

fn open_external(url: &str) {
    let _ = Command::new("xdg-open").arg(url).spawn();
}

fn create_template_file() {
    let path = default_template_path();
    if let Err(error) = write_scene_template(&NewSceneArgs {
        path: path.clone(),
        kind: TemplateKind::Preset,
        source: None,
        preset: Preset::Aurora,
    }) {
        eprintln!("failed to create scene template: {error:#}");
        return;
    }
    let _ = Command::new("xdg-open").arg(path).spawn();
}

fn default_template_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wallpaper-engine-scene.toml")
}
