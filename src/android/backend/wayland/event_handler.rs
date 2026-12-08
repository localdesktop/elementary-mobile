use crate::android::{
    accessibility,
    backend::wayland::{
        compositor::{send_frames_surface_tree, ClientState, State},
        write_guest_output_state, CentralizedEvent, TouchMode, WaylandBackend,
    },
    clipboard,
    external_display::PointerEvent,
};
use smithay::backend::input::{AxisSource, ButtonState};
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::{render_elements, Id, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::{draw_render_elements, CommitCounter};
use smithay::backend::renderer::{Color32F, Frame, Renderer};
use smithay::input::keyboard::FilterResult;
use smithay::input::pointer::{self, CursorImageStatus, CursorImageSurfaceData};
use smithay::utils::{Physical, Point, Rectangle, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::ToplevelSurface;
use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, Event, InputEvent, KeyboardKeyEvent, PointerAxisEvent,
        PointerButtonEvent,
    },
    output::{Mode, Scale},
};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use winit::event_loop::{ActiveEventLoop, ControlFlow};

/// Linux input event code for the left mouse button (`BTN_LEFT`).
const BTN_LEFT: u32 = 0x110;
/// Linux input event code for the right mouse button (`BTN_RIGHT`).
const BTN_RIGHT: u32 = 0x111;
/// Linux input event code for the middle mouse button (`BTN_MIDDLE`).
const BTN_MIDDLE: u32 = 0x112;
/// External display pixels the cursor moves per phone pixel the finger moves.
const TRACKPAD_SPEED: f64 = 1.5;
/// What the phone shows while it is a trackpad.
const TRACKPAD_COLOR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);
/// Pixels a wheel notch scrolls, as libinput reports for a mouse wheel.
const WHEEL_STEP: f64 = 15.0;

/// Physical pointer buttons currently held by Android.
///
/// Android's `button_state()` describes the state *after* an event. On some devices a button
/// release is therefore delivered with an empty mask and winit reports it as a left-button
/// release. Retaining the compositor-side state lets us reconcile that malformed release with
/// the one button that is actually held, preventing a permanent Wayland pointer grab.
static PRESSED_POINTER_BUTTONS: LazyLock<Mutex<HashSet<u32>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/**
 * As we currently use Xwayland, there is only 1 surface
 */
fn get_surface(state: &State) -> Option<ToplevelSurface> {
    state
        .xdg_shell_state
        .toplevel_surfaces()
        .iter()
        .next()
        .cloned()
}

fn pointer_focus(
    state: &State,
) -> Option<(
    smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    Point<f64, smithay::utils::Logical>,
)> {
    get_surface(state).map(|surface| (surface.wl_surface().clone(), (0f64, 0f64).into()))
}

fn emit_pointer_motion(
    compositor: &mut crate::android::backend::wayland::Compositor,
    x: f64,
    y: f64,
    time: u32,
) {
    let pointer = compositor.pointer.clone();
    let state = &mut compositor.state;
    if let Some(focus) = pointer_focus(state) {
        let serial = SERIAL_COUNTER.next_serial();
        let delta = Point::from((x, y)) - pointer.current_location();
        pointer.motion(
            state,
            Some(focus.clone()),
            &pointer::MotionEvent {
                location: (x, y).into(),
                serial,
                time,
            },
        );
        // In the same frame, so Xwayland moves its relative pointer device (see `State`).
        pointer.relative_motion(
            state,
            Some(focus),
            &pointer::RelativeMotionEvent {
                delta,
                delta_unaccel: delta,
                utime: time as u64 * 1000,
            },
        );
        pointer.frame(state);
    }
}

fn focus_keyboard(compositor: &mut crate::android::backend::wayland::Compositor) {
    let state = &mut compositor.state;
    if let Some(surface) = get_surface(state) {
        compositor.keyboard.set_focus(
            state,
            Some(surface.wl_surface().clone()),
            SERIAL_COUNTER.next_serial().into(),
        );
    }
}

fn emit_pointer_button(
    compositor: &mut crate::android::backend::wayland::Compositor,
    button: u32,
    state: ButtonState,
    time: u32,
) {
    let pointer = compositor.pointer.clone();
    let compositor_state = &mut compositor.state;
    pointer.button(
        compositor_state,
        &pointer::ButtonEvent {
            button,
            state,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        },
    );
    pointer.frame(compositor_state);
}

/// Press a button. Also moves keyboard focus to the surface under the pointer.
fn emit_pointer_press(
    compositor: &mut crate::android::backend::wayland::Compositor,
    button: u32,
    time: u32,
) {
    focus_keyboard(compositor);
    emit_pointer_button(compositor, button, ButtonState::Pressed, time);
}

/// Release a button.
fn emit_pointer_release(
    compositor: &mut crate::android::backend::wayland::Compositor,
    button: u32,
    time: u32,
) {
    emit_pointer_button(compositor, button, ButtonState::Released, time);
}

/// Release every physical pointer button known to be held.
fn release_physical_pointer_buttons(
    compositor: &mut crate::android::backend::wayland::Compositor,
    time: u32,
) {
    let buttons = {
        let mut pressed = PRESSED_POINTER_BUTTONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pressed.drain().collect::<Vec<_>>()
    };

    for button in buttons {
        emit_pointer_button(compositor, button, ButtonState::Released, time);
    }
}

/// Reconcile an Android/winit button event with the compositor's known button state.
fn reconcile_pointer_button(button: u32, state: ButtonState) -> u32 {
    let mut pressed = PRESSED_POINTER_BUTTONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    match state {
        ButtonState::Pressed => {
            pressed.insert(button);
            button
        }
        ButtonState::Released => {
            let resolved = if pressed.contains(&button) {
                button
            } else if pressed.len() == 1 {
                // Android reports an empty post-release mask on several devices. winit maps that
                // to BTN_LEFT, so use the sole held button as the real release target.
                *pressed.iter().next().expect("set length was checked")
            } else {
                button
            };
            pressed.remove(&resolved);
            resolved
        }
    }
}

/// A full tap: move to the location, then a press immediately followed by a release.
fn emit_pointer_click(
    compositor: &mut crate::android::backend::wayland::Compositor,
    button: u32,
    x: f64,
    y: f64,
    time: u32,
) {
    emit_pointer_motion(compositor, x, y, time);
    emit_pointer_press(compositor, button, time);
    emit_pointer_release(compositor, button, time);
}

/// Arm the long press once the finger has stayed put for `ViewConfiguration`'s timeout.
///
/// No button is sent here: moving afterwards starts a drag with the left button held, lifting
/// instead fires a right click. Called from the redraw loop, which already ticks every frame.
fn poll_long_press(backend: &mut WaylandBackend) {
    if backend.touch_mode != TouchMode::Undecided || backend.touch_points.len() != 1 {
        return;
    }
    let (Some(down_time), Some(down_position)) =
        (backend.touch_down_time, backend.touch_down_position)
    else {
        return;
    };
    let now = backend.clock.now().as_millis() as u64;
    if now.saturating_sub(down_time) < backend.long_press_timeout_ms {
        return;
    }

    backend.touch_mode = TouchMode::LongPress;
    if backend.is_trackpad() {
        return;
    }
    // Anchor the pointer where the finger landed, so a drag selects from there.
    emit_pointer_motion(
        &mut backend.compositor,
        down_position.x,
        down_position.y,
        now as u32,
    );
}

pub fn handle(event: CentralizedEvent, backend: &mut WaylandBackend, event_loop: &ActiveEventLoop) {
    match event {
        CentralizedEvent::CloseRequested => {
            event_loop.exit();
        }
        CentralizedEvent::Redraw => {
            poll_long_press(backend);

            if let Err(error) = redraw(backend) {
                log::error!("Redraw failed; dropping renderer until next resume: {error}");
                backend.graphic_renderer = None;
                accessibility::set_runtime_active(false);
                event_loop.set_control_flow(ControlFlow::Wait);
                return;
            }

            // Redraw the application.
            //
            // It's preferable for applications that do not render continuously to render in
            // this event rather than in AboutToWait, since rendering in here allows
            // the program to gracefully handle redraws requested by the OS.

            // Draw.

            // Queue a RedrawRequested event.
            //
            // You only need to call this if you've determined that you need to redraw in
            // applications which do not always need to. Applications that redraw continuously
            // can render here instead.
            if let Some(winit) = backend.graphic_renderer.as_ref() {
                winit.window().request_redraw();
            }
        }
        CentralizedEvent::Input(event) => match event {
            InputEvent::Keyboard { event } => {
                let compositor = &mut backend.compositor;
                let state = &mut compositor.state;
                let serial = SERIAL_COUNTER.next_serial();
                let time = compositor.start_time.elapsed().as_millis() as u32;
                compositor.keyboard.input::<(), _>(
                    state,
                    event.key_code(),
                    event.state(),
                    serial,
                    time,
                    |_, _, _| {
                        //
                        FilterResult::Forward
                    },
                );
            }
            InputEvent::TouchDown { event } => {
                // Just move the cursor. Which button (if any) this gesture sends is only known
                // once the finger moves, lifts, or sits still long enough to be a long press.
                emit_pointer_motion(
                    &mut backend.compositor,
                    event.x(),
                    event.y(),
                    event.time_msec(),
                );
            }
            InputEvent::TouchMotion { event } => {
                let time = event.time_msec();

                // The centralizer only emits motion in Drag mode, and flips into it on the
                // first move after a long press — that transition is where the grab starts.
                if !backend.pointer_pressed {
                    emit_pointer_press(&mut backend.compositor, BTN_LEFT, time);
                    backend.pointer_pressed = true;
                }

                emit_pointer_motion(&mut backend.compositor, event.x(), event.y(), time);
            }
            InputEvent::TouchUp { event } => {
                let time = event.time_msec();

                if backend.pointer_pressed {
                    // End of a drag.
                    emit_pointer_motion(&mut backend.compositor, event.x, event.y, time);
                    emit_pointer_release(&mut backend.compositor, BTN_LEFT, time);
                    backend.pointer_pressed = false;
                } else {
                    match event.mode {
                        // A tap: left click where the finger lifted.
                        TouchMode::Undecided => emit_pointer_click(
                            &mut backend.compositor,
                            BTN_LEFT,
                            event.x,
                            event.y,
                            time,
                        ),
                        // Held still, then lifted without moving: a context menu, as on Android.
                        TouchMode::LongPress => emit_pointer_click(
                            &mut backend.compositor,
                            BTN_RIGHT,
                            event.x,
                            event.y,
                            time,
                        ),
                        // A scroll consumed the gesture; nothing to click.
                        TouchMode::Scroll | TouchMode::Drag | TouchMode::Move => {}
                    }
                }
            }
            InputEvent::TouchCancel { event } => {
                if backend.pointer_pressed {
                    emit_pointer_release(&mut backend.compositor, BTN_LEFT, event.time() as u32);
                    backend.pointer_pressed = false;
                }
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                emit_pointer_motion(
                    &mut backend.compositor,
                    event.x(),
                    event.y(),
                    event.time_msec(),
                );
            }
            InputEvent::PointerButton { event, .. } => {
                let state = event.state();
                let button = reconcile_pointer_button(event.button_code(), state);
                focus_keyboard(&mut backend.compositor);
                emit_pointer_button(&mut backend.compositor, button, state, event.time_msec());
            }
            InputEvent::PointerAxis { event } => {
                // A second finger can turn an in-progress drag into a scroll; drop the button
                // the drag was holding rather than scrolling with it down.
                if backend.pointer_pressed {
                    emit_pointer_release(&mut backend.compositor, BTN_LEFT, event.time_msec());
                    backend.pointer_pressed = false;
                }
                let horizontal_amount = event
                    .amount(Axis::Horizontal)
                    .unwrap_or_else(|| event.amount_v120(Axis::Horizontal).unwrap_or(0.0) / 120.);
                let vertical_amount = event
                    .amount(Axis::Vertical)
                    .unwrap_or_else(|| event.amount_v120(Axis::Vertical).unwrap_or(0.0) / 120.);
                let horizontal_amount_discrete = event.amount_v120(Axis::Horizontal);
                let vertical_amount_discrete = event.amount_v120(Axis::Vertical);

                {
                    let mut frame =
                        pointer::AxisFrame::new(event.time_msec()).source(event.source());
                    if horizontal_amount != 0.0 {
                        frame = frame.relative_direction(
                            Axis::Horizontal,
                            event.relative_direction(Axis::Horizontal),
                        );
                        frame = frame.value(Axis::Horizontal, horizontal_amount);
                        if let Some(discrete) = horizontal_amount_discrete {
                            frame = frame.v120(Axis::Horizontal, discrete as i32);
                        }
                    }
                    if vertical_amount != 0.0 {
                        frame = frame.relative_direction(
                            Axis::Vertical,
                            event.relative_direction(Axis::Vertical),
                        );
                        frame = frame.value(Axis::Vertical, vertical_amount);
                        if let Some(discrete) = vertical_amount_discrete {
                            frame = frame.v120(Axis::Vertical, discrete as i32);
                        }
                    }
                    if event.amount(Axis::Horizontal) == Some(0.0) {
                        frame = frame.stop(Axis::Horizontal);
                    }
                    if event.amount(Axis::Vertical) == Some(0.0) {
                        frame = frame.stop(Axis::Vertical);
                    }
                    let compositor = &mut backend.compositor;
                    let pointer = compositor.pointer.clone();
                    pointer.axis(&mut compositor.state, frame);
                    pointer.frame(&mut compositor.state);
                }
            }
            _ => {}
        },
        CentralizedEvent::TrackpadMotion { dx, dy, time } => {
            if backend.touch_mode == TouchMode::Drag && !backend.pointer_pressed {
                emit_pointer_press(&mut backend.compositor, BTN_LEFT, time as u32);
                backend.pointer_pressed = true;
            }
            let size = backend.compositor.state.size;
            let cursor = &mut backend.cursor_position;
            cursor.x = (cursor.x + dx * TRACKPAD_SPEED).clamp(0.0, (size.w - 1).max(0) as f64);
            cursor.y = (cursor.y + dy * TRACKPAD_SPEED).clamp(0.0, (size.h - 1).max(0) as f64);
            let cursor = backend.cursor_position;
            emit_pointer_motion(&mut backend.compositor, cursor.x, cursor.y, time as u32);
        }
        CentralizedEvent::TrackpadUp {
            mode,
            fingers,
            time,
        } => {
            let cursor = backend.cursor_position;
            if backend.pointer_pressed {
                emit_pointer_release(&mut backend.compositor, BTN_LEFT, time as u32);
                backend.pointer_pressed = false;
                return;
            }
            let button = match (mode, fingers) {
                (TouchMode::Undecided, 1) => BTN_LEFT,
                (TouchMode::Undecided, 2) | (TouchMode::LongPress, 1) => BTN_RIGHT,
                (TouchMode::Undecided, _) => BTN_MIDDLE,
                _ => return,
            };
            emit_pointer_click(
                &mut backend.compositor,
                button,
                cursor.x,
                cursor.y,
                time as u32,
            );
        }
        // The desktop is on the external display, so the phone's own window doesn't size it.
        CentralizedEvent::Resized { .. } if backend.is_trackpad() => paint_trackpad(backend),
        CentralizedEvent::Resized { size, .. } => resize_desktop(backend, size),
        CentralizedEvent::Focus(true) => clipboard::on_focus(backend.android_app.clone()),
        CentralizedEvent::Focus(false) => {
            let time = backend.compositor.start_time.elapsed().as_millis() as u32;

            // Android can interrupt a gesture without delivering its release/cancel event.
            // Unwind both synthesized touch drags and physical mouse grabs before the app is
            // backgrounded so input works immediately when focus returns.
            if backend.pointer_pressed {
                emit_pointer_release(&mut backend.compositor, BTN_LEFT, time);
                backend.pointer_pressed = false;
            }
            release_physical_pointer_buttons(&mut backend.compositor, time);
            backend.reset_touch_state();
            backend.key_counter = 0;
        }
        _ => (),
    }
}

/// Size the desktop to the phone's window, less what the Android keyboard covers of it.
fn resize_desktop(backend: &mut WaylandBackend, window: Size<i32, Physical>) {
    let size: Size<i32, Physical> = (window.w, (window.h - backend.keyboard_inset).max(1)).into();
    backend.compositor.state.size = (size.w, size.h).into();

    if let Some(output) = &backend.compositor.output {
        output.change_current_state(
            Some(Mode {
                size: size.into(),
                refresh: 60000,
            }),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
    }

    // From the whole window, so the UI keeps its size while the keyboard is up.
    let guest_scale =
        crate::core::config::guest_ui_scale(backend.guest_scale_factor, window.w, window.h);
    write_guest_output_state(size.w, size.h, guest_scale);

    if let Some(surface) = get_surface(&backend.compositor.state) {
        surface.xdg_toplevel().configure(size.w, size.h, vec![]);
    }
}

/// The Android keyboard on the phone's screen now covers its bottom `inset` pixels: fit the
/// desktop above it, as Android apps do, so the text field being typed into stays in sight.
pub fn set_keyboard_inset(backend: &mut WaylandBackend, inset: i32) {
    if inset == backend.keyboard_inset {
        return;
    }
    backend.keyboard_inset = inset;
    if backend.is_trackpad() {
        return;
    }
    let window = match &backend.graphic_renderer {
        Some(winit) => winit.window_size(),
        None => return,
    };
    resize_desktop(backend, window);
}

/// Show the phone's screen as a blank trackpad; `TrackpadControls` draws its outline on top.
pub fn paint_trackpad(backend: &mut WaylandBackend) {
    if let Some(winit) = backend.graphic_renderer.as_mut() {
        if let Err(error) = winit.paint_window(TRACKPAD_COLOR) {
            log::warn!("Failed to paint the trackpad: {error}");
        }
    }
}

/// A mouse on the external display, or one plugged into the phone: it moves the cursor, and its
/// buttons and wheel go straight to the desktop.
pub fn on_external_pointer(backend: &mut WaylandBackend, event: PointerEvent) {
    let time = event.time_ms as u32;
    let size = backend.compositor.state.size;
    let (x, y) = if event.relative {
        // Mouse counts, scaled up on monitors larger than 1080p so crossing them is no chore.
        let speed = (size.w as f64 / 1920.0).max(1.0);
        let cursor = backend.cursor_position;
        (cursor.x + event.x * speed, cursor.y + event.y * speed)
    } else {
        (event.x, event.y)
    };
    backend.cursor_position = (
        x.clamp(0.0, (size.w - 1).max(0) as f64),
        y.clamp(0.0, (size.h - 1).max(0) as f64),
    )
        .into();
    let cursor = backend.cursor_position;
    emit_pointer_motion(&mut backend.compositor, cursor.x, cursor.y, time);

    // `MotionEvent.BUTTON_PRIMARY`, `BUTTON_SECONDARY` and `BUTTON_TERTIARY`.
    for (mask, button) in [(1, BTN_LEFT), (2, BTN_RIGHT), (4, BTN_MIDDLE)] {
        let was = backend.external_buttons & mask != 0;
        let is = event.buttons & mask != 0;
        if is && !was {
            emit_pointer_press(&mut backend.compositor, button, time);
        } else if was && !is {
            emit_pointer_release(&mut backend.compositor, button, time);
        }
    }
    backend.external_buttons = event.buttons;

    if event.scroll_x != 0.0 || event.scroll_y != 0.0 {
        // Android scrolls up and left with positive values, Wayland down and right.
        let mut frame = pointer::AxisFrame::new(time).source(AxisSource::Wheel);
        if event.scroll_x != 0.0 {
            frame = frame
                .value(Axis::Horizontal, event.scroll_x * WHEEL_STEP)
                .v120(Axis::Horizontal, (event.scroll_x * 120.0) as i32);
        }
        if event.scroll_y != 0.0 {
            frame = frame
                .value(Axis::Vertical, -event.scroll_y * WHEEL_STEP)
                .v120(Axis::Vertical, (-event.scroll_y * 120.0) as i32);
        }
        let compositor = &mut backend.compositor;
        let pointer = compositor.pointer.clone();
        pointer.axis(&mut compositor.state, frame);
        pointer.frame(&mut compositor.state);
    }
}

render_elements! {
    SurfaceElement<=GlesRenderer>;
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Solid=SolidColorRenderElement,
}

fn redraw(backend: &mut WaylandBackend) -> Result<(), String> {
    let Some(winit) = backend.graphic_renderer.as_mut() else {
        return Ok(());
    };

    let size = winit.output_size();
    let damage = Rectangle::from_size(size);
    let trackpad = winit.external_surface().is_some();
    {
        let (renderer, mut framebuffer) = winit
            .bind()
            .map_err(|error| format!("Failed to bind EGL surface: {error}"))?;

        let compositor = &mut backend.compositor;

        // Elements are drawn front to back, so the cursor goes first.
        let mut elements = Vec::new();
        if trackpad {
            let position = backend.cursor_position.to_physical(1.0).to_i32_round();
            match &compositor.state.cursor_image {
                CursorImageStatus::Surface(surface) => {
                    let hotspot = with_states(surface, |states| {
                        states
                            .data_map
                            .get::<CursorImageSurfaceData>()
                            .map(|data| data.lock().unwrap().hotspot)
                    })
                    .unwrap_or_default();
                    elements.extend(
                        render_elements_from_surface_tree::<_, WaylandSurfaceRenderElement<_>>(
                            renderer,
                            surface,
                            position - hotspot.to_physical(1),
                            1.0,
                            1.0,
                            Kind::Cursor,
                        )
                        .into_iter()
                        .map(SurfaceElement::Surface),
                    );
                }
                // The client didn't provide an image; a small square at least shows where it is.
                CursorImageStatus::Named(_) => {
                    elements.push(SurfaceElement::Solid(SolidColorRenderElement::new(
                        Id::new(),
                        Rectangle::new(position, (8, 8).into()),
                        CommitCounter::default(),
                        Color32F::new(1.0, 1.0, 1.0, 1.0),
                        Kind::Cursor,
                    )));
                }
                CursorImageStatus::Hidden => {}
            }
        }
        for surface in compositor.state.xdg_shell_state.toplevel_surfaces() {
            elements.extend(
                render_elements_from_surface_tree::<_, WaylandSurfaceRenderElement<_>>(
                    renderer,
                    surface.wl_surface(),
                    (0, 0),
                    1.0,
                    1.0,
                    Kind::Unspecified,
                )
                .into_iter()
                .map(SurfaceElement::Surface),
            );
        }

        let mut frame = renderer
            .render(&mut framebuffer, size, Transform::Flipped180)
            .map_err(|error| format!("Failed to render frame: {error:?}"))?;
        frame
            .clear(Color32F::new(0.0, 0.0, 0.0, 1.0), &[damage])
            .map_err(|error| format!("Failed to clear frame: {error:?}"))?;
        draw_render_elements(&mut frame, 1.0, &elements, &[damage])
            .map_err(|error| format!("Failed to draw render elements: {error:?}"))?;
        // We rely on the nested compositor to do the sync for us.
        let _ = frame
            .finish()
            .map_err(|error| format!("Failed to finish frame: {error:?}"))?;

        let time = compositor.start_time.elapsed().as_millis() as u32;
        for surface in compositor.state.xdg_shell_state.toplevel_surfaces() {
            send_frames_surface_tree(surface.wl_surface(), time);
        }
        if let CursorImageStatus::Surface(surface) = &compositor.state.cursor_image {
            send_frames_surface_tree(surface, time);
        }

        match compositor.listener.accept() {
            Ok(Some(stream)) => match compositor
                .display
                .handle()
                .insert_client(stream, Arc::new(ClientState::default()))
            {
                Ok(client) => compositor.clients.push(client),
                Err(error) => log::error!("Failed to insert Wayland client: {error}"),
            },
            Ok(None) => {}
            Err(error) => log::error!("Failed to accept Wayland client: {error}"),
        }

        compositor
            .display
            .dispatch_clients(&mut compositor.state)
            .map_err(|error| format!("Failed to dispatch clients: {error}"))?;
        compositor
            .display
            .flush_clients()
            .map_err(|error| format!("Failed to flush clients: {error}"))?;
    }

    // It is important that all events on the display have been dispatched and flushed to clients
    // before swapping buffers because this operation may block.
    winit
        .submit(Some(&[damage]))
        .map_err(|error| format!("Failed to submit frame: {error}"))?;

    Ok(())
}
