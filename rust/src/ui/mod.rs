pub(crate) mod cli;
#[cfg(feature = "gui")]
pub(crate) mod gui;
pub(crate) mod tui;

pub(crate) use cli::run_cli_mode;
#[cfg(feature = "gui")]
pub(crate) use gui::{run_gui, run_gui2};
pub(crate) use tui::run_tui_mode;
