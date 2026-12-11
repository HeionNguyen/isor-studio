# Verified Crate Reference: `gpui` v`0.2.2` (Rust 2024 Edition)

Authoritative API signatures extracted directly from the workspace-locked `gpui = "0.2.2"` crate (`Cargo.lock`). Read this file instead of scanning `~/.cargo/registry`.

---

## 1. Core Types & Unified Context Model (`gpui 0.2.2` vs `0.1`)

- `App` replaces old `AppContext` struct; `AppContext` is now a trait implemented by `App`, `Context<'a, T>`, `AsyncApp`, `TestAppContext`, and `VisualTestContext`.
- `Entity<T>` replaces old `Model<T>` / `View<T>`. Any `Entity<V>` where `V: Render` is a View.
- `Context<'a, T>` dereferences (`Deref`/`DerefMut`) directly to `App`. Window-specific operations live on `&mut Window` (passed alongside `&mut Context<Self>`).

```rust
use gpui::prelude::*;
use gpui::{
    App, AsyncApp, Bounds, Context, Element, ElementId, Entity, FocusHandle, Focusable,
    Global, GlobalElementId, InspectorElementId, IntoElement, KeyBinding, LayoutId,
    Pixels, Render, RenderOnce, SharedString, Subscription, Task, TestAppContext,
    VisualTestContext, WeakEntity, Window, actions, div, fill, point, px, rgb, rgba, size,
};
```

---

## 2. Stateful Views (`Render`) & Stateless Components (`RenderOnce`)

```rust
pub trait Render: 'static + Sized {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement;
}

#[derive(IntoElement)]
pub struct PillButton {
    id: ElementId,
    label: SharedString,
}

impl RenderOnce for PillButton {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div().id(self.id).child(self.label)
    }
}
```

---

## 3. Custom GPU Primitives (`Element` — Note `source_location` & `inspector_id`!)

In `gpui 0.2.2`, `Element` requires `source_location` and passes `inspector_id: Option<&InspectorElementId>` to all 3 lifecycle phases:

```rust
pub trait Element: 'static + IntoElement {
    type RequestLayoutState: 'static;
    type PrepaintState: 'static;

    fn id(&self) -> Option<ElementId>;
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState);

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState;

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    );
}
```
- Quad painting inside `paint`: `window.paint_quad(fill(bounds, rgb(0x1E222A)));`

---

## 4. Entity Read/Update, Event Listeners & Rust 2024 Async `spawn`

- **Creating & Mutating Entities:**
  ```rust
  let entity: Entity<MyState> = cx.new(|cx: &mut Context<MyState>| MyState::new(cx));
  let val = entity.read_with(cx, |state: &MyState, _app: &App| state.bpm);
  entity.update(cx, |state: &mut MyState, cx: &mut Context<MyState>| {
      state.bpm = 124.0;
      cx.notify();
  });
  ```
- **View Action / Click Listeners (`cx.listener`):**
  ```rust
  div()
      .track_focus(&self.focus_handle)
      .on_action(cx.listener(|this: &mut Self, _act: &TogglePlay, window: &mut Window, cx: &mut Context<Self>| {
          this.toggle_play(window, cx);
      }))
  ```
- **Async Background/Foreground Tasks (`Context::spawn` uses Rust 2024 `AsyncFnOnce`!):**
  ```rust
  // Signature: pub fn spawn<AsyncFn, R>(&self, f: AsyncFn) -> Task<R>
  // where AsyncFn: AsyncFnOnce(WeakEntity<T>, &mut AsyncApp) -> R + 'static
  let rx = backend.subscribe_events();
  let task: Task<()> = cx.spawn(async move |weak_this: WeakEntity<Self>, cx: &mut AsyncApp| {
      while let Ok(evt) = rx.recv().await {
          let ok = weak_this.update(cx, |this, cx| {
              this.apply_backend_event(evt);
              cx.notify();
          });
          if ok.is_err() {
              break;
          }
      }
  });
  // Store `task` in a struct field (dropping `Task<T>` cancels it unless `.detach()` is called).
  ```
- **Pure Compute / Blocking Offload:** `let job = cx.background_spawn(async move { /* heavy I/O */ });`

---

## 5. Actions, Keybindings & Headless `#[gpui::test]`

- **Defining & Binding Actions:**
  ```rust
  actions!(isor_workspace, [TogglePlay, Undo, Redo, ToggleBottomDrawer, FocusChat]);
  cx.bind_keys([
      KeyBinding::new("space", TogglePlay, Some("WorkspaceShell")),
      KeyBinding::new("cmd-e", ToggleBottomDrawer, Some("WorkspaceShell")),
  ]);
  ```
- **Deterministic Headless Tests (`TestPlatform` — opens zero OS windows!):**
  ```rust
  #[cfg(test)]
  mod tests {
      use super::*;
      use gpui::{TestAppContext, VisualTestContext};

      #[gpui::test]
      fn shell_toggles_drawers_and_dispatches_play(cx: &mut TestAppContext) {
          cx.update(|app| register_keybindings(app));
          let (view, cx): (Entity<WorkspaceShell>, &mut VisualTestContext) =
              cx.add_window_view(|window, cx| WorkspaceShell::new(mock_backend, window, cx));

          cx.dispatch_action(ToggleBottomDrawer);
          cx.run_until_parked();

          let is_open = view.read_with(cx, |shell, _| shell.is_bottom_drawer_open());
          assert!(!is_open);
      }
  }
  ```
  *(Note: Never call `entity.as_mut(cx)` on `TestAppContext` — it panics by design; always use `entity.update(cx, ...)` or `entity.read_with(cx, ...)`).*

---

## 6. Discovered Quirks & Production Patterns

- **Negated `KeyBinding` Context Predicates Across Focus Ancestors (`Slice 01`):**
  In `gpui = "0.2.2"`, a `KeyBinding` predicate such as `"IsorWorkspace && !ChatInput"` is evaluated per depth up the focus stack. Even when a child input carries `.key_context("ChatInput")`, an outer ancestor carrying only `.key_context("IsorWorkspace")` still satisfies `"IsorWorkspace && !ChatInput"` and consumes keys like `Space` or `Esc` before the child's `on_key_down` runs.
  - **Verified Pattern:** Subscribe to `cx.on_focus(&input_focus, window, |_, _, cx| cx.notify())` and `cx.on_blur(&input_focus, window, |_, _, cx| cx.notify())` (storing both `Subscription` handles on the view), and include `"ChatInput"` in the root workspace `.key_context(...)` string whenever `input_focus.is_focused(window)` is `true`.

- **Monotonic `RevisionId` Guard on `StudioBackendHandle::subscribe_events()` (`Slice 01`):**
  `subscribe_events()` immediately enqueues the current `BackendEvent::SnapshotUpdated` on subscription while bounded channels use `async_channel::Sender::force_send` to retain the newest resting snapshot under burst load. GPUI view event loops (`apply_backend_event`) MUST guard `if next.revision_id < self.snapshot.revision_id { return; }` before replacing `self.snapshot` so an initial queued snapshot never regresses a newer state already installed on the view.

- **`VisualTestContext::debug_bounds` Requires `&'static str` Selector (`Slice 02`):**
  In `gpui = "0.2.2"`, `pub fn debug_bounds(&mut self, selector: &'static str) -> Option<Bounds<Pixels>>` requires a `'static` string slice and cannot accept a dynamically allocated `String` returned by a selector helper (e.g., `midi_clip_selector(...)`).
  - **Verified Pattern:** In `#[gpui::test]`, assert the dynamic selector helper's output against a `'static` literal (`assert_eq!(midi_clip_selector(...), "timeline-clip-...");`) and pass that `'static` literal to `vcx.debug_bounds("timeline-clip-...")`.

- **Single-Reference Event Payloads for `RenderOnce` Callbacks with `cx.listener` (`Slice 02`):**
  `Context::listener<E: ?Sized>` has the signature `Fn(&mut T, &E, &mut Window, &mut Context<T>) + 'static -> impl Fn(&E, &mut Window, &mut App) + 'static`, requiring a single borrowed event payload `&E`.
  - **Verified Pattern:** Define `RenderOnce` component callback fields with single-reference payloads (e.g., `Fn(&Option<LoopRange>, &mut Window, &mut App)`, `Fn(&(TrackId, ClipId), &mut Window, &mut App)`, `Fn(&ProjectCommand, &mut Window, &mut App)`) so parent `Render` views can bind them directly via `cx.listener(...)` without adapter closures.

- **Waking Idle (`0` FPS When Stopped) `Element::paint` Telemetry Loops Without `cx.notify()` (`Slice 03`):**
  In `gpui = "0.2.2"` (`gpui-0.2.2/src/window.rs:1644-1657, 3361-3364`), `Window::request_animation_frame(&self)` internally calls `self.current_view()`, which runs `self.invalidator.debug_assert_paint_or_prepaint()` (`"this method can only be called during request_layout, prepaint, or paint"`) and `self.rendered_entity_stack.last().copied().unwrap()`. **Do NOT call `window.request_animation_frame()` directly inside `DrawPhase::None` input/focus/action handlers (`on_key_down`, `on_key_up`, `on_focus`, `on_click`)** — doing so panics at runtime! Meanwhile, `Window::refresh(&mut self)` schedules a window layout + paint pass without marking any `Entity<V>` dirty (`0` `Render::render` churn), whereas `cx.notify()` marks the owning entity dirty for re-render. When 120Hz lock-free `Element::paint` elements stop calling `window.request_animation_frame()` while transport is stopped (`0` idle FPS), ephemeral input handlers (e.g. `Cmd+K` live MIDI dispatching `SendLiveMidi` on `cx.background_executor()` with `0` `SnapshotUpdated` events) leave telemetry readouts (`MIDI In` LED, `RT CPU %`, `PeakMeter`s) visually frozen unless explicitly woken.
  - **Verified 2-Stage Wake Pattern (`0` `cx.notify()`):**
    1. In `DrawPhase::None` input/focus handlers (`on_key_down`, `on_key_up`, `on_focus`), arm a bounded lock-free wake-frame countdown (`AtomicU32`, e.g. `16` frames via `kick_midi_wake(16)`) **and** schedule a coalesced next-frame refresh via `window.on_next_frame(|window, _cx| window.refresh())` (drains on the next macOS `CVDisplayLink` VSync in `window.rs:1026-1048` to run `window.draw(cx)` without emitting `cx.notify()`).
    2. Inside `Element::paint` (`DrawPhase::Paint`, where `current_view()` is valid), call `window.request_animation_frame()` while `active || paint_state.consume_midi_wake_frame()`. This bridges asynchronous `background_executor` dispatch, CoreAudio callback latency, and synth release decay while keeping `IsorWorkspace::render_count()` unchanged and settling cleanly back to `0` FPS once `active == false` and the atomic countdown hits `0`.

- **`VisualTestContext` / `TestPlatform` Frame Redraws, Root View Mounting & `KeyDownEvent` Shape (`Slice 03`):**
  - Calling `window.request_animation_frame()` inside a bare `VisualTestContext::draw` closure without a mounted root `Entity<V>` panics inside GPUI (`window.rs` `current_view.unwrap()`); always mount custom `Element`s inside a root view via `cx.add_window_view(...)` (or `open_window`).
  - In `#[gpui::test]` (`TestPlatform` / `VisualTestContext`), `vcx.run_until_parked()` drains foreground/background async executors without running a continuous 120Hz `CADisplayLink` timer, so calling `window.request_animation_frame()` inside `Element::paint` will not spin-hang `run_until_parked()`.
  - `vcx.simulate_mouse_move(...)` skips redraws if hover state does not change, whereas `vcx.update(|window, _| window.refresh())` or `vcx.simulate_resize(...)` deterministically drives layout + `Element::paint` passes (note: resizing an uncached root view also invokes `Render::render`). For zero-notify 120Hz tests, assert `workspace.render_count()` stays unchanged across telemetry bursts + `vcx.run_until_parked()`, then trigger a deterministic paint pass (`window.refresh()` / `simulate_resize`) to assert lock-free `Element::paint` atomic probes.
  - `gpui::KeyDownEvent` in `0.2.2` exposes fields `{ keystroke, is_held }` only (there is no `prefer_character_input` field).

- **`Styled` Default Flexbox Stretch & `VisualTestContext::debug_bounds` Selector Retention (`Slice 04`):**
  - `gpui::Styled` exposes `.items_start()`, `.items_center()`, `.items_end()`, and `.items_baseline()` — there is **no** `.items_stretch()` method because GPUI flex containers default `align_items` to stretch automatically.
  - `VisualTestContext::debug_bounds(selector)` retains previously painted selectors in the window's debug-bounds map across subsequent redraws rather than clearing absent selectors. To verify conditional view transitions in `#[gpui::test]`, assert that the newly mounted branch's selector transitions from `None` (before first mount) to `Some(...)` after the transition.

- **`on_drop::<ExternalPaths>` Propagation & Cooperative `TestDispatcher` Blocking Semantics (`Slice 05`):**
  - **External file drop bubbling (`gpui-0.2.2/src/elements/div.rs:2092-2113`, `window.rs:3647-3656`):** `FileDropEvent::Submit` maps to `MouseUpEvent`; the first matching inner `on_drop::<ExternalPaths>` listener takes `cx.active_drag` and calls `cx.stop_propagation()`. Nested drop targets (e.g., an individual track lane inside a workspace container) therefore do not trigger duplicate imports when both register `on_drop::<ExternalPaths>`.
  - **Blocking media jobs vs `cx.background_executor()`:** In `#[gpui::test]`, GPUI 0.2.2 `TestDispatcher` polls `cx.background_executor()` cooperatively on a single thread. Dispatching synchronous blocking media I/O/DSP (`ImportMedia`, `ExportMedia`) directly on `cx.background_executor()` can starve concurrent control-plane or `CancelJob` tasks. Route synchronous media jobs onto a dedicated bounded named OS worker thread (`"isor-workspace-media"`) with an RAII `AtomicUsize` in-flight counter and an out-of-band cancellation lane.

- **Keymap Action Precedence Over Bubble-Phase `on_key_down` for Layered `Escape` Dismissal (`Slice 07`):**
  In `gpui = "0.2.2"`, registered keymap action bindings (e.g., `KeyBinding::new("escape", BlurChat, Some("ChatInput"))`) match and dispatch before bubble-phase `on_key_down` handlers on child elements. If a child text input hosts a transient popup (such as an `@bot` mention autocomplete menu) and relies solely on `on_key_down` to handle `Escape`, the root `BlurChat` action intercepts the keystroke first, blurring the input while leaving the popup visibly open.
  - **Verified Pattern:** Inside the root action handler (`on_blur_chat_action`), check and dismiss transient child popups first (`if self.chat_feed.dismiss_autocomplete() { cx.notify(); return; }`) before blurring focus back to the workspace root, and verify two-step `Escape` behavior in a full-workspace `#[gpui::test]` rather than only an isolated child-view test.
