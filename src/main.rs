#![windows_subsystem = "windows"]

mod app;
mod audio;
mod desktop;
mod enhancement;
mod gpu;
mod history;
mod models;
mod settings;
mod speech;
mod translation;

fn main() {
    if let Err(error) = app::run() {
        desktop::show_error(&error);
    }
}
