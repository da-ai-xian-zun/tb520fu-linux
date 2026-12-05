[中文](gestures.md)

# Touch and Touchpad Gestures

This desktop adds a set of gestures tailored for the touchscreen and the keyboard folio's touchpad. Window and workspace gestures come from the Niri patches ([`niri/patches/`](../niri/patches/)), while top bar, Control Center, lock screen, and on-screen keyboard gestures live in [`desktop-rust/`](../desktop-rust/README.en.md). Unpatched upstream Niri only includes the items marked "built into Niri" below.

## Touchscreen

### Overview, Columns, and Workspaces

Use three or more fingers simultaneously:

| Gesture | Action |
|---|---|
| Pinch in | Open Overview |
| Spread out inside Overview | Close Overview; if your fingers are over a window when spreading, focus switches to that window |
| Swipe horizontally | Scroll window columns left or right |
| Swipe vertically | Switch workspaces |

Gestures track finger movement directly, end as soon as any finger lifts, and settle with inertia. Once a multi-finger gesture begins, the touch sequence is cancelled for client apps.

### Windows

Each window has a pill-shaped handle centered at its top edge:

| Gesture | Action |
|---|---|
| Tap the handle | Open the window menu |
| Drag the handle | Move the window without holding `Super` on a keyboard |
| Drag a window onto the lower half of another window | Stack them into the same column |
| Drag the gap between two columns | Resize both columns together, snapping at 1/3, 1/2, and 2/3 |
| Double-tap the gap between two columns | Reset both columns to 50% width |
| Drag the outer edge of a single column | Resize that column |
| Drag the horizontal gap between stacked windows in a column | Adjust their relative heights |
| Drag the border or corners of a floating window | Resize the floating window |

### Top Bar and Console

| Gesture | Action |
|---|---|
| Pull down from the left or right half of the top bar | Pull down the console: Control Center appears on the side you pulled from, notifications on the opposite side, and the app launcher in the middle |
| Swipe up from the bottom edge or empty space of the console | Dismiss the console |
| Tap a notification banner | Activate the corresponding app |
| Swipe up on a notification banner | Dismiss that notification |

The console tracks your finger during the drag and snaps open or closed based on release velocity and position. Pulling from the dead-center clock area of the top bar does not open the console.

### Lock Screen

Tap anywhere on the lock screen to bring up the password field; the lock screen's built-in on-screen keyboard appears automatically when typing.

### On-Screen Keyboard

| Gesture | Action |
|---|---|
| Two-finger pinch in | Switch from docked or split layout to floating mode |
| Two-finger spread out | Return from floating mode to docked layout |
| Drag the bottom bar of the floating keyboard | Move the floating keyboard |
| Long-press a letter key | Pick alternate characters |
| Long-press Backspace | Repeat delete |
| Slide left or right on the space bar | Move the text cursor |
| Flick up on a key | Type the secondary symbol printed on that key |

The last two gestures are enabled by default and can be turned off from the keyboard's toolbox menu.

### System Settings

When the window is narrow enough to show a single pane, swipe right from the left edge to go back.

## Touchpad

The touchpad runs on libinput with tap-to-click and natural scrolling enabled by default:

| Gesture | Action |
|---|---|
| One-finger tap | Left click (built into Niri) |
| Two-finger tap, or press the bottom-right corner | Right click (built into Niri) |
| Tap and immediately drag | Drag (built into Niri) |
| Two-finger scroll | Scroll (built into Niri) |
| Three-finger horizontal swipe | Scroll window columns left or right (built into Niri) |
| Three-finger vertical swipe | Switch workspaces (built into Niri); when the console is open, a three-finger swipe up closes it |
| Three- or four-finger pinch | Toggle Overview; a two-finger pinch also works while Overview is open |
| Two-finger swipe down from the top edge of the touchpad | Pull down the console regardless of where the pointer is on screen |
| Two-finger swipe down while the pointer is on the top bar | Pull down the console |
| Two-finger swipe up while the console is open | Dismiss the console |
| Two-finger swipe up on the lock screen | Show the password prompt |

Because the keyboard folio's touchpad is fairly short vertically, upstream Niri's four-finger vertical swipe for Overview is disabled in favor of pinch.

Disable-while-typing is active to prevent palm taps, and folding the keyboard folio behind the tablet disables the touchpad completely.

## Keyboard Shortcuts

Press `Super+Shift+/` for the full shortcut overlay. Shortcuts tied to the desktop components include:

| Shortcut | Action |
|---|---|
| `Super+D` | Open the console and app launcher |
| `Super+A` | Open Control Center |
| `Super+N` | Open Notification Center |
| `Super+O` | Toggle Overview |
| `Super+K` | Show or hide the on-screen keyboard |
| `Super+I` | Open System Settings |
| `Super+Shift+S` | Take a screenshot for stylus annotation |
| `Super+Shift+N` | Open a quick note |

These bindings live in [`desktop-rust/niri/`](../desktop-rust/niri/) and can be customized as needed.
