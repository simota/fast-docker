use anyhow::{bail, Context, Result};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSCellImagePosition, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_foundation::NSString;
use std::cell::OnceCell;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::str::FromStr;
use std::sync::Mutex;

pub const COMMAND: &str = "__menubar";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Starting,
    Running { containers: usize },
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Status::Starting => f.write_str("starting"),
            Status::Running { containers } => write!(f, "running {containers}"),
        }
    }
}

impl FromStr for Status {
    type Err = anyhow::Error;

    fn from_str(line: &str) -> Result<Status> {
        match line.split_once(' ') {
            None if line == "starting" => Ok(Status::Starting),
            Some(("running", n)) => Ok(Status::Running { containers: n.parse()? }),
            _ => bail!("unknown menu bar status: {line}"),
        }
    }
}

impl Status {
    fn symbol(self) -> &'static str {
        match self {
            Status::Starting => "hourglass",
            Status::Running { containers: 0 } => "shippingbox",
            Status::Running { .. } => "shippingbox.fill",
        }
    }

    fn badge(self) -> String {
        match self {
            Status::Starting | Status::Running { containers: 0 } => String::new(),
            Status::Running { containers } => containers.to_string(),
        }
    }

    fn description(self) -> String {
        match self {
            Status::Starting => "fast-docker: starting".into(),
            Status::Running { containers: 0 } => "fast-docker: running, no containers".into(),
            Status::Running { containers: 1 } => "fast-docker: running, 1 container".into(),
            Status::Running { containers } => format!("fast-docker: running, {containers} containers"),
        }
    }
}

pub struct MenuBar {
    pipe: Mutex<Option<ChildStdin>>,
}

impl MenuBar {
    pub fn launch() -> MenuBar {
        let pipe = std::env::current_exe()
            .and_then(|exe| Command::new(exe).arg(COMMAND).stdin(Stdio::piped()).spawn())
            .map(|child| child.stdin)
            .unwrap_or_else(|e| {
                eprintln!("menu bar: {e}");
                None
            });
        MenuBar { pipe: Mutex::new(pipe) }
    }

    pub fn show(&self, status: Status) {
        let mut pipe = self.pipe.lock().unwrap();
        if let Some(Err(e)) = pipe.as_mut().map(|p| writeln!(p, "{status}")) {
            eprintln!("menu bar: {e}");
            *pipe = None;
        }
    }
}

struct Icon {
    item: Retained<NSStatusItem>,
    description: Retained<NSMenuItem>,
}

thread_local! {
    static ICON: OnceCell<Icon> = const { OnceCell::new() };
}

impl Icon {
    fn new(mtm: MainThreadMarker) -> Icon {
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let description = NSMenuItem::new(mtm);
        description.setEnabled(false);
        menu.addItem(&description);
        item.setMenu(Some(&menu));
        Icon { item, description }
    }

    fn draw(&self, status: Status) {
        let text = NSString::from_str(&status.description());
        self.description.setTitle(&text);
        let Some(button) = self.item.button(self.description.mtm()) else { return };
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(status.symbol()), Some(&text));
        button.setImage(image.as_deref());
        button.setImagePosition(NSCellImagePosition::ImageLeading);
        button.setTitle(&NSString::from_str(&status.badge()));
        button.setToolTip(Some(&text));
    }
}

fn follow(input: impl BufRead) -> Result<()> {
    for line in input.lines() {
        let status: Status = line?.parse()?;
        DispatchQueue::main().exec_async(move || {
            ICON.with(|icon| {
                if let Some(icon) = icon.get() {
                    icon.draw(status);
                }
            })
        });
    }
    Ok(())
}

pub fn main() -> Result<i32> {
    let mtm = MainThreadMarker::new().context("the menu bar needs the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    ICON.with(|icon| icon.get_or_init(|| Icon::new(mtm)).draw(Status::Starting));
    std::thread::spawn(|| {
        let code = match follow(io::stdin().lock()) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("menu bar: {e:#}");
                1
            }
        };
        std::process::exit(code);
    });
    app.run();
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_survives_the_pipe() {
        for status in [Status::Starting, Status::Running { containers: 0 }, Status::Running { containers: 12 }] {
            assert_eq!(status.to_string().parse::<Status>().unwrap(), status);
        }
        for line in ["", "running", "running x", "stopped"] {
            assert!(line.parse::<Status>().is_err(), "{line}");
        }
    }

    #[test]
    fn each_state_looks_different() {
        let look = |s: Status| (s.symbol(), s.badge());
        assert_eq!(look(Status::Starting), ("hourglass", String::new()));
        assert_eq!(look(Status::Running { containers: 0 }), ("shippingbox", String::new()));
        assert_eq!(look(Status::Running { containers: 3 }), ("shippingbox.fill", "3".to_string()));
    }
}
