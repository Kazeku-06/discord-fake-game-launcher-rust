#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use winit::event::{Event, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoop};
use winit::window::WindowBuilder;

fn main() {
    let display_name = std::env::args()
        .nth(1)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Game".to_string());

    let event_loop = EventLoop::new().expect("Failed to create event loop");

    let window = WindowBuilder::new()
        .with_title(&display_name)
        .with_inner_size(winit::dpi::LogicalSize::new(480u32, 200u32))
        .build(&event_loop)
        .expect("Failed to create window");

    // Keep window alive for the duration of the loop
    let _ = &window;

    event_loop
        .run(move |event, elwt| {
            elwt.set_control_flow(ControlFlow::Wait);
            if let Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } = event
            {
                elwt.exit();
            }
        })
        .expect("Event loop error");
}
