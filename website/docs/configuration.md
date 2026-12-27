# Configuration

Edit `~/.config/ratspace/ratspace.toml`, then run `ratspace reload`.

<details>
<summary>Download the default config</summary>

[View defaults](../../crates/ratspace/config/ratspace.toml) or create a config without overwriting an existing file.

```sh
config="${XDG_CONFIG_HOME:-$HOME/.config}/ratspace/ratspace.toml"
test -e "$config" || curl -fsSL --create-dirs --remove-on-error \
  https://ratspace.io/ratspace.toml -o "$config"
```

</details>

## Key bindings

Hold <kbd>Super</kbd> for these shortcuts. To change it, set `leader` in each mode's bindings, starting with `[bindings.multiplexer]`.

| Key | Action |
| --- | --- |
| <kbd>N</kbd> or <kbd>Enter</kbd> | Open a terminal |
| <kbd>Q</kbd> or <kbd>Shift</kbd> + <kbd>Q</kbd> | Close the pane |
| <kbd>H</kbd> / <kbd>L</kbd> | Previous or next pane. In Space, cycle across tabs. |
| <kbd>A</kbd> / <kbd>Shift</kbd> + <kbd>A</kbd> | [Jump to an alert](api.md#program-status) or return |
| <kbd>M</kbd> / <kbd>R</kbd> | Move or resize with arrows. <kbd>Enter</kbd> finishes. |
| <kbd>E</kbd> | Open scrollback in your editor |
| <kbd>P</kbd> | [Pin or unpin a pane across tabs](api.md#sticky-panes) |
| <kbd>T</kbd> / <kbd>X</kbd> | Open or close a tab |
| <kbd>1</kbd> to <kbd>9</kbd> | Switch to a tab or create an empty one |
| <kbd>Shift</kbd> + <kbd>1</kbd> to <kbd>9</kbd> | Move the pane to a tab and follow it |
| <kbd>Shift</kbd> + <kbd>Enter</kbd> | Switch between an app and its shell |
| <kbd>W</kbd> | Close the app |
| <kbd>C</kbd> | Open the [component picker](components.md#open-a-component) |
| <kbd>Space</kbd> | Toggle Space |
| <kbd>S</kbd> in Space | [Draw a snapshot](snapshots.md) |
| <kbd>D</kbd> | Detach from your [session](sessions.md) |

New panes and tabs inherit the current directory. Add <kbd>Shift</kbd> to <kbd>Super</kbd>+<kbd>N</kbd> or <kbd>Super</kbd>+<kbd>T</kbd> to start in your home directory.

<kbd>Ctrl</kbd>+click a path like `src/main.rs:42:7` to jump there in [Explorer](components.md#explorer), or an underlined URL to open it.

<details id="vi-mode">
<summary>Vi mode shortcuts</summary>

Press <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Space</kbd> to navigate scrollback. Press <kbd>i</kbd> to return to the prompt.

| Key | Action |
| --- | --- |
| <kbd>h</kbd> <kbd>j</kbd> <kbd>k</kbd> <kbd>l</kbd> or arrow keys | Move the cursor |
| <kbd>w</kbd> <kbd>b</kbd> <kbd>e</kbd> | Jump by word |
| <kbd>0</kbd> <kbd>^</kbd> <kbd>$</kbd> | Line start, first nonblank or end |
| <kbd>g</kbd> <kbd>G</kbd> | Oldest or newest row |
| <kbd>H</kbd> <kbd>M</kbd> <kbd>L</kbd> | Top, middle or bottom of the screen |
| <kbd>Ctrl</kbd>+<kbd>U</kbd> / <kbd>Ctrl</kbd>+<kbd>D</kbd> | Scroll half a page |
| <kbd>Ctrl</kbd>+<kbd>B</kbd> / <kbd>Ctrl</kbd>+<kbd>F</kbd> | Scroll a page |
| <kbd>v</kbd> / <kbd>V</kbd> / <kbd>Ctrl</kbd>+<kbd>V</kbd> | Select characters, lines or a block |
| <kbd>y</kbd> / <kbd>Y</kbd> | Copy the selection or copy to the end of the line |
| <kbd>/</kbd> or <kbd>?</kbd> | Search forward or backward (regex) |
| <kbd>n</kbd> / <kbd>N</kbd> | Next or previous match |
| <kbd>Tab</kbd> / <kbd>Shift</kbd>+<kbd>Tab</kbd> | Next or previous link |
| <kbd>Enter</kbd> | Confirm search or open link |
| <kbd>Esc</kbd> | Cancel search or clear selection |

</details>

## Keyboard layout

Set an XKB layout and run `ratspace reload`. Omit `layout` to use the XKB default.

```toml
[keyboard]
layout = "fr" # or "de", "us(dvorak)"
```

Shortcuts use unshifted characters. On AZERTY, rebind the tab shortcuts to the symbols on the number row.

## Scrolling

Set `natural_scroll` to reverse scroll direction for touchpads and wheels, then run `ratspace reload`. It applies to terminal scrollback, component panes, forwarded apps, Space panning, tab swipes and zoom.

```toml
[pointer]
natural_scroll = true
touchpad_scroll_speed = 1.5
```

## Status bar

Hold <kbd>Super</kbd> for tab numbers or <kbd>Super</kbd>+<kbd>Shift</kbd> for the full bar.
Use [i3status](https://i3wm.org/docs/i3status.html) or any [i3bar-compatible](https://i3wm.org/docs/i3bar-protocol.html) command.

```toml
[bar]
command = ["i3status"]
position = "bottom"
font_size = 18.0
```

## Animations

Under `[compositor.animations]`, set durations in milliseconds, such as `tab_ms = 140`. Use `0` to skip one animation or `enabled = false` to disable all.

Session rendering follows the display refresh rate up to 60 FPS. Change `max_fps` under `[output]` to set a different limit. Check it with `ratspace workspace stats`.

## Wallpaper

Use a PNG, JPEG or WebP in the multiplexer. Space keeps its starfield.

```toml
[theme]
background_image = "~/Pictures/wallpaper.jpg"
pane_opacity = 0.8
```

`pane_opacity` ranges from `0.0` (transparent) to `1.0` (opaque). Relative paths start at the config directory.
