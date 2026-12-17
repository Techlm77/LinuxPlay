//! `linuxplay probe-input`: a plain window that prints the mouse wheel,
//! buttons, keys and typed text it receives, raw and as the stream window would send
//! them to a host. For finding out what a mouse or a desktop delivers, and
//! for checking a host's input injection from the other end.

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use sdl3::event::Event;
use sdl3::keyboard::Scancode;
use sdl3::pixels::Color;

use crate::input::InputMapper;

/// Open the window (fullscreen, so injected input lands on it) and print
/// what arrives for `seconds`, or until Escape.
pub fn run(seconds: u64) -> Result<()> {
    sdl3::hint::set("SDL_APP_ID", "io.github.techlm77.LinuxPlay");
    let sdl = sdl3::init().map_err(|e| anyhow!("starting SDL: {e}"))?;
    let video = sdl.video().map_err(|e| anyhow!("no display to open a window on: {e}"))?;
    let window = video
        .window("LinuxPlay input probe", 800, 600)
        .fullscreen()
        .build()
        .map_err(|e| anyhow!("opening the window: {e}"))?;
    let mut events = sdl.event_pump().map_err(|e| anyhow!("starting the event loop: {e}"))?;
    // Text events show what the keys typed, Shift and all.
    video.text_input().start(&window);
    println!("probe: {} window open for {seconds} s", video.current_video_driver());

    let mapper = InputMapper::new();
    let (mut wheel_x, mut wheel_y, mut wheels, mut motions) = (0.0f32, 0.0f32, 0u32, 0u32);
    let end = Instant::now() + Duration::from_secs(seconds);
    'run: while Instant::now() < end {
        for event in events.poll_iter() {
            match &event {
                Event::Quit { .. } | Event::KeyDown { scancode: Some(Scancode::Escape), .. } => break 'run,
                Event::MouseWheel { x, y, direction, mouse_x, mouse_y, .. } => {
                    wheels += 1;
                    wheel_x += x;
                    wheel_y += y;
                    println!("wheel x={x} y={y} direction={direction:?} at={mouse_x:.0},{mouse_y:.0} sends={:?}", mapper.translate(&event));
                }
                Event::MouseMotion { .. } => motions += 1,
                Event::MouseButtonDown { mouse_btn, .. } => println!("button {mouse_btn:?} down"),
                Event::MouseButtonUp { mouse_btn, .. } => println!("button {mouse_btn:?} up"),
                Event::KeyDown { scancode: Some(s), repeat: false, .. } => println!("key {s:?} down"),
                Event::TextInput { text, .. } => println!("text {text:?}"),
                _ => {}
            }
        }
        // Wayland only shows a window once it has drawn something.
        if let Ok(mut surface) = window.surface(&events) {
            let _ = surface.fill_rect(None, Color::RGB(24, 32, 56));
            let _ = surface.update_window();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("probe: wheel events={wheels} total x={wheel_x} y={wheel_y}; pointer motions={motions}");
    Ok(())
}
