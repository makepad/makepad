# makepad-xr-ui

Headset UI for makepad apps that stream their XR view to a headset. Every app gets the same
wrist menu, cards, pointing, haptic ticks and grab-to-edit.

`examples/xr` shows all of it end to end in one file.

## Adding XR to an app

1. **Crates.**
   - `makepad-xr-stream`: the XR server, the caption control and the desktop mirror.
   - `makepad-xr-nav`: move, turn and scale the scene with the grips and sticks.
   - `makepad-xr-ui`: this crate.

   The headset runs the companion app, which shows the stream. The app itself never builds for
   the headset.

2. **Register the script modules** in `AppMain::script_mod`:

   ```rust
   makepad_xr_stream::serve_script_mod(vm);
   makepad_xr_ui::script_mod(vm);
   ```

3. **Put the caption control in the window's caption:**
   `xr := XrCaptionButton{app: "my-app"}`. It starts the app's XR server and pairs a device
   by its PIN. When a headset links, the process gets an XR display (`cx.xr_display()`).
   Optionally, an `XrMirrorView{}` somewhere shows the headset's left eye.

4. **Write a widget that draws the XR pass.** It can be 1x1 in the caption.
   - Once `cx.xr_display()` is true, make a `DrawPass` with colour and depth textures.
   - Call `set_as_xr_pass`, then `cx.xr_start_presenting()`, plus
     `cx.xr_set_see_through(true)` for mixed reality.
   - Each `Event::XrUpdate` carries the head, controllers and hands. Step your UI and edits
     from it, feed `XrNav::update` what is left, then redraw.
   - When drawing, begin the pass and render the panels' textures inside it
     (`menu.render(cx)`). Then draw the scene in a `Cx3d`, with the cards last
     (`menu.draw(cx3d)`, `panel.draw(cx3d, &card)`). The server takes the frame when the pass
     ends.

## What the app supplies

- **Menu rows.** Declare `#[live] menu: XrWristMenu`. Each frame, call
  `menu.panel.set(key, |rows| ...)` with a key for what the rows show. The rows are written
  only when the key changes:
  - `row(Height::Fixed(52.0))` or `row(Height::Fill)` (for lists);
  - then cells: `button`, `toggle`, `entry` (pressable text in a `Tone`), `text`,
    `heading`, `blank` and `slider(id, value, width)` (value in 0..1), each with a `Width`.
    Update a slider with `panel.set_slider_value(id, value)` without changing the rows' key:
    its track and knob are geometry and do not repaint the text texture.

  `menu.step(state, &buttons, now)` opens the menu, places it and finds the hover: the cell
  the right tip touches (a controller's tip or a tracked hand's fingertip, within `POKE_M` of
  the card on either side), else the cell the right aim ray meets. It returns the cell pressed
  this frame and the hover and press haptics. The trigger/index pinch presses the hovered
  cell; so does the tip pushed `PUSH_M` through the card's face, at the cell it went through
  (once per touch: it presses again after coming back out in front, and the trigger does not
  press that touch again). `MenuStep::slider` reports `SliderDrag { id, value, ended }`: a
  trigger/index pinch captures a slider until release, a push until the tip comes back out,
  following the aim or the touching tip even outside the cell, clamped to its ends.
  Release reports `ended: true`; travel ticks every 5% with `haptic::HOVER`.

  The menu opens with `MenuOpen::Button(XrController::CLICK_Y)` by default. Apps whose buttons
  all belong to a game use `MenuOpen::WristTurn` instead. With tracked hands, the menu shows
  while the left palm is open and turned up.

- **Cards.** Declare `#[live] card: XrPanel` with its texel size and width in metres
  (`XrPanel{height: 128.0 meters: 0.12}`). Write its rows the same way, then place it:
  - `Card::beside(hand, head, size)`: next to a hand;
  - `Card::facing(at, head, size)`: turned to the head;
  - `Card::pinned(at, yaw, size)`: fixed in the room.

  `XrPanel::draw_in` takes a room-to-scene matrix, for passes whose scene is not the room.

- **Edits.** Implement `EditSink<YourEdit>` on the app's edit path. One commit is one undo
  step. Keep a `GrabEdits` for the items the hands move:
  - When a grab ends, call `commit(items, edit, sink)`.
  - Once the edit has a job id, call `sent(job)`. A synchronous sink calls it with the
    document's new version.
  - When the document is rebuilt, call `settle(job, held, settled)` so items stop showing
    their local move.
  - Until then, `waiting(i)` says an item is still on its way.

- **Haptics.** Use `haptic::{HOVER, PRESS, GRAB, SNAP, LIMIT}`. Call `.play(cx, hand)` for one
  tick, or collect a frame's ticks in `Haptics` and call `play` once.

- **Input.** `input::{aim, tip, trigger, grab}` work for controllers and tracked hands.
  The controller interaction point is its aim pose, with no added offset (see `input`'s
  OpenXR pose definitions). A hand touches at its index fingertip and grabs at its
  thumb/index pinch midpoint. Either controller trigger or grip holds a grab, with
  press/release hysteresis; releasing both drops it. `place_tip` puts synthetic input
  at exactly the requested point; its illustrative palm spacing affects synthetic data only.

  Keep an `InteractionFilter` and call `apply(state, state.time)` once per input update.
  Use that copy for pointing, hover and dragging; keep the incoming state for rendering
  controllers/hands and for navigation. The timestamp follows the display grid, avoiding
  UI/network arrival jitter in the filter's time step. Tracking loss and jumps reset it.

  Declare `#[live] tips: XrTips`, call `tips.set_input(state)` to distinguish controllers
  from tracked hands, then `tips.draw(cx3d, input::tips(filtered), touching)` (or `draw_in`).
  Controllers show a 6 cm tapered stylus with its apex exactly at the interaction point;
  touching lights and lengthens it toward the controller. A bright 3 mm dot marks the
  apex. Tracked hands show only that dot at the fingertip.

  Step one `Buttons` per frame. With draggables, use `menu.prepare(state, &buttons, now)`
  to place/hit-test the menu, let touched draggables claim each hand via `buttons.claim(i)`,
  then use `menu.interact(state, &buttons, &mut step)`. Existing captures own the hand
  through release; a new near drag wins over a button or selection from the same press.
  An existing menu slider reserves its hand before new drags. Advance all edge detectors
  on the original button values even while claimed; gate actions on `buttons.claimed(i)`.
  Apps without draggables can keep using `menu.step`. `mask_grab` clears both controller
  grab controls and the index pinch for downstream consumers that do not track edges.
  Pass raw grips to navigation except for hands actually captured by edits; empty-space
  grip navigation is unchanged.

Panel colours come from the system theme: `color_bg_app`, `color_outset`, `color_focus` for
toggles that are on, `color_text`, and the error, warning, info and success colours for tones.

## Split rendering

Keep the host authoritative for actions. Use `server.split_active()` for markers and require
`server.multi_quad_active()` as well for panels. Turn off `set_render_local_mode` on each
component when its corresponding capability goes away. The toggle skips host painting while
layout, hit testing, slider state and wrist placement continue. Route actions through a single
input path per control so a remote press and the streamed controller trigger cannot both fire it.

Build `makepad_desk_link::xr::LocalOverlayFrame` snapshots as follows.

- Call `tips.set_input(state)` and export `tips.to_local_tips_state(touching)`. Leave both
  `overrides` empty to follow live tracking. Custom overrides are absolute room poses.
- `shapes.write_local_shapes(&mut frame.shapes)` reuses a list. `shapes.to_local_shapes()`
  returns a new one. Set optional `LocalShape::ACTIVE` or `PULSE` bits on individual items.
- Use `panel.to_local_quad_panel(panel_id, card.pose(), card.size)` for a room card.
  `menu.to_local_quad_panel(panel_id, state)` returns a wrist card when open. To attach a
  card to a tracked anchor, set `anchor` and give a relative pose. Poses are metres xyz
  followed by a unit quaternion xyzw. Every interactive cell needs a stable action id
  unique within its panel. Keep panel ids stable across frames.
- Populate `omit_flags` for the items skipped in the eyes. Send the complete frame with
  `server.set_split_overlay(frame)`. Removing a panel from the list hides it. Keep within
  `Cx::MAX_XR_QUADS` and leave any extra cards in the host eye pass.

On the headset, register this crate's `script_mod` and create one `RemoteRenderer::new(cx)`
per connection. Advertise multi-quad only when `cx.xr_quad_limit()` reports usable dimensions.

1. Pass every overlay in order to `renderer.set_overlay(cx, frame)`. The first is complete.
   Later messages may use `KEEP_SHAPES` or `KEEP_PANELS` to retain an unchanged list.
2. Each tracking update, call `renderer.step(state, &mut events).play(cx)`. Send the appended
   events back to the server and clear the buffer. HOVER values are 1 on entry and 0 on exit.
   PRESS and RELEASE delimit a capture. TOGGLE reports the desired boolean value, SLIDER
   reports the stepped value in the declared range. Hand 0 is left and hand 1 is right.
3. Within the XR pass, call `renderer.render(cx2d)` for quads. It returns the submitted count.
   After writing scene depth, call `renderer.draw(cx3d, state)` for the 3D overlays in room
   coordinates. Movement updates only quad poses. Content and input changes repaint the card.
4. Call `renderer.reset(cx)` on disconnect or when split mode is switched off.
