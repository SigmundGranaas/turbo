// This binary draws maps on Run, whose programs compile as tasks of the process's executor: it carries one.
vermeer_work_executor::carry!();

mod app;
mod gpu;
mod input;
mod map_host;
mod runtime;
mod schedule;
mod styles;
mod surface;
mod ui;

fn main() {
    app::run();
}
