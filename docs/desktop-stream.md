# meshtop desktop stream

`meshtop desktop stream` sends the screen of the account that runs it as H.265
or H.264 video on stdout and takes input on stdin. It is the fast way to open a
host's desktop: VNC sends the whole framebuffer as it is (a Mac's Screen Sharing
server tops out near 20 updates a second at 3200 by 2400, at about 150 Mbit/s
while a window moves), and this sends video scaled to the viewer, at a bitrate
the link can carry.

It runs over a pipe the caller already trusts, normally `ssh -T host meshtop
desktop stream`. It opens no TCP port. `meshtop watch` reports hosts that can do
it in their `stream` field. It runs on macOS and on Linux under Dwerg; elsewhere
the command answers `unavailable` and the viewer stays on VNC.

## Why the capture is a separate app

macOS gives Screen Recording and Accessibility to an app, by its code
signature, after a person turns a switch on in System Settings. A process
started over ssh is filed under `sshd-keygen-wrapper`, so granting it would let
every ssh login record the screen. The capture and the input injection
therefore live in `Meshtop Desktop.app` (`desktop-helper/`), signed with one
certificate and the identifier `dev.formalsnake.meshtop.desktop`, so the
switches stay on across updates.

`meshtop desktop stream` only connects the two:

1. It writes a launchd job to `~/Library/Application Support/meshtop/desktop/`
   (mode 0700) and bootstraps it into the account's `gui/<uid>` domain. The job
   has a unix socket there, `stream.sock`, mode 0600. launchd starts the app in
   the desktop session when something connects, which is what makes macOS file
   the capture under the app.
2. It joins its stdin and stdout to that socket.

The helper checks that the peer is its own uid, serves any number of viewers,
and exits three seconds after the last one leaves. Nothing captures the screen
while nobody watches.

The uid is the whole check, so turning the switches on gives the screen and
its input to every program this account runs: any of them can open the socket.
That is the reach an ssh login into the account is meant to have here, and no
other account gets it. macOS shows its recording indicator in the menu bar
while a viewer watches. The app is signed with the hardened runtime, so a
program cannot load its own code into the app instead.

`meshtop desktop setup` asks the app which switches are on, raises macOS's
prompt for the ones that are off and prints the steps. The app is only listed
in System Settings after "Open System Settings" is pressed on that prompt, and
macOS prompts once per entry. An entry left by a copy of the app that has
since moved keeps it out of the list for good, so setup first clears the entry
of any switch that is off (`tccutil reset ScreenCapture|PostEvent`). Screen
Recording is needed to watch. Posting input (listed under Accessibility; macOS
27 calls the list Device Control and Data Access) is needed to control and is
only asked for when a viewer is not view only. View only is enforced in the
helper: it drops input from a viewer that asked for it, whatever that viewer
sends.

Only the console session wakes the displays and keeps them awake. Screen
Sharing can give a second login its own virtual display. ScreenCaptureKit
captures that display in the login's GUI domain and input goes to the same
session through the Quartz session event tap.

### The prompt macOS repeats

An app that records a display without the system's window picker is asked
about at the Mac itself: "bypass the system private window picker", the first
time it records and again about every 30 days (the period is
`kScreenCapturePrivacyHintPolicy` in
`~/Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist`).
Recording runs while the prompt is up. The helper recognises it as a window of
the system's alert process that appears as capture starts and sends `notice`
while it is there, so a viewer can say that the Mac is asking. If the answer
is no, the stream ends with `recording_consent`.

Apple's `com.apple.developer.persistent-content-capture` entitlement ends the
prompt for remote desktop software (Jump Desktop Connect carries it). It is a
restricted entitlement: Apple grants it on request, and macOS only starts an
app that claims it when the app is signed with a Developer ID certificate and
embeds the provisioning profile that grants it. With both in hand, add the key
to `desktop-helper/entitlements.plist` and build with `MESHTOP_SIGN_IDENTITY`
and `MESHTOP_PROVISION_PROFILE` set. A self-signed certificate cannot carry it.

The app is found beside the `meshtop` binary, beside its `bin` directory, in
`~/Applications` or in `/Applications`; `MESHTOP_DESKTOP_HELPER` overrides.
`desktop-helper/build.sh [dir]` builds and signs it.

## Linux

`crates/desktop` is the Linux side, inside the `meshtop` binary: there is no
helper app and no daemon. The process an ssh login starts connects to the
Wayland socket in the account's `$XDG_RUNTIME_DIR`, serves one viewer and ends
with it.

| part | how |
|---|---|
| capture | `ext-image-copy-capture-v1`, straight into GPU memory, one request per frame and only when the rate control has room for one |
| conversion | a Vulkan compute shader to NV12, BT.709 limited range |
| encoding | NVENC on NVIDIA, a V4L2 memory-to-memory encoder elsewhere (Apple's AVE under Aurora Silicon) |
| pointer and keys | two `uinput` devices, made when a viewer that is not view only configures the stream |
| text | keys of the active layout where it has them, `virtual-keyboard-v1` for the rest |
| clipboard | `ext-data-control-v1`, read only for a `copySelection` |

There is no portal in it: the portal asks at the machine on every start. The
compositor has to offer these protocols to `meshtop` instead. Dwerg does that
for the programs in `allowed-programs`, under `[privacy]` in its settings:

```toml
[privacy]
allowed-programs = ["/opt/fspec/current/bin/meshtop"]
```

The path may be a link. The file, the link and every folder on the way have to
be writable by root alone, or any program of the account could put itself
there. Every program that runs as the account can start `meshtop`, so this
gives them the screen, as the switches do on macOS.

A locked session needs a second list, `allowed-at-lock`, beside the first one.
A program on both sees the lock screen and nothing under it, and the lock
screen shows a sign while it does. Without it nothing is captured until the
session is unlocked.

The account also needs write access to `/dev/uinput`, by a udev rule such as
`KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"`.
Without it a viewer can only watch, and `config.input` is false.
`meshtop desktop setup` says which of the two is missing.

What differs from macOS:

- When no picture came for 8 seconds the stream ends with `not_on_screen`. That
  is a session behind another one, or a locked one without `allowed-at-lock`.
- A viewer that is view only does not wake a display that is off.
- Behind the lock Dwerg turns the displays off after `screen-off`, also while
  somebody watches. The picture stands still then, and any input lights them.
- Text that needs `virtual-keyboard-v1` is dropped at the lock screen. Keys of
  the layout arrive there.
- Apple's encoder takes at most 4096 by 4096 pixels, so all displays together
  can fall back to H.264 where one display gets H.265.
- With displays on two GPUs each one converts its own, and the encoder gets
  the parts together.

## Wire format

Both directions carry frames: `u32 length | u8 type | payload`. Every integer
on the wire is unsigned and big endian, in the payloads too. The length counts
the type byte and is at least 1 and at most 16,777,216 (16 MiB); a reader that
meets another length closes the connection, since it cannot find the next
frame. A frame can arrive in any number of pieces. Unknown types are skipped. JSON payloads are
UTF-8 objects; unknown keys are ignored.

Host to viewer:

| type | name | payload |
|---|---|---|
| 1 | hello | `{version, displays, lossReports}`, first message of a working stream; `lossReports` is true when the host understands the loss byte of an ack |
| 2 | config | `{display, width, height, codec, input, fellBack}`, before the first video frame and again whenever one of them changes, see below |
| 3 | video | 17 byte header, then one access unit of `config.codec` in Annex B |
| 4 | stats | `{bitrate, fps, scale}`, what the rate control is aiming at |
| 5 | unavailable | `{reason, detail?, displays?}`, then the stream ends |
| 6 | displays | `{displays}`, when a display is added, removed or changes mode |
| 7 | notice | `{notice?}`: something at the host the viewer should say; without `notice` the last one is over |
| 8 | clipboard | UTF-8 text up to 64 KiB, only for Command-C with `copySelection` |

Viewer to host:

| type | name | payload |
|---|---|---|
| 16 | configure | `{display, viewport: {width, height}, scale, mode, viewOnly, codecs?}` |
| 17 | ack | 5 or 6 bytes: `u32` sequence, `u8` frames waiting in the decoder (255 for more), and only over datagrams `u8` loss; one per video frame |
| 18 | input | one input event, below |
| 19 | keyframe | empty: the viewer lost its decoder state |

A display is `{id, name, main, x, y, width, height, pixelWidth, pixelHeight,
modes}`. `id` is the display's UUID and survives a replug. `x`, `y`, `width`
and `height` are points in the global desktop layout (an external display left
of the main one has a negative `x`). `modes` are the desktop sizes it can
switch to: `{width, height, pixelWidth, pixelHeight, current}`.

`configure.display` is a display id, `"all"` for every display joined into one
picture in the layout's arrangement, or null for the main display. A display
that is gone falls back to the main one and `config.fellBack` says so.
`scale` is `fit` (scaled on the host to fit `viewport`, never above the
display's own pixels), `native`, or a fraction such as `0.5`. `mode` asks the
host to switch that display to a desktop size while it is watched. The first viewer to
request a mode owns it until it releases the display, then the next requester
takes over. The helper restores the original mode when the last request ends
or the helper exits. View-only sessions and missing displays skip the saved mode.
Mode requests coalesce to at most one change per second. `config.input` is false when control
was asked for and Accessibility is off.

`configure.codecs` lists what the viewer decodes, best first: `"hevc"` and
`"h264"`. The host takes the first one it can encode, skips names it does not
know and falls back to H.264, which is also what a viewer without the list
gets. A viewer that finds out later that it cannot decode a codec sends
`configure` again without it, and ignores (but acknowledges) video until the
`config` that answers it. The host can also go from H.265 to H.264 by itself,
when its encoder fails; when H.264 fails too, the stream ends with
`unavailable`, reason `encoder`. A failed codec is not tried again in that
session. H.265 pictures go up to 8192 by 4320, H.264 up to 4096 by 2304; a
larger one is scaled down to fit.

The video header is 17 bytes:

| offset | type | field |
|---|---|---|
| 0 | `u8` | flags: 1 key frame, 2 refinement (the same picture again, sharper); other bits are 0 |
| 1 | `u32` | sequence |
| 5 | `u64` | capture time on the host's monotonic clock, in microseconds |
| 13 | `u32` | the `n` of the last input event applied before the capture, 0 for none |

The access unit starts at offset 17, with every NAL unit behind a start code.

`sequence` grows with every picture given to the encoder and wraps after
2^32 - 1. The encoder leaves pictures out, so numbers are missing from the
stream: a gap is not a lost frame, and nothing refers to the missing picture.
A viewer decodes every frame it receives, in order, and must not ask for a key
frame because of a gap. It acknowledges every video frame it receives, also
one it cannot decode or throws away, with that frame's own number. An
acknowledgement also covers every earlier frame, in the order they were sent:
the host looks up the frame with that number, and a number it does not have in
flight covers nothing. Comparing numbers would go wrong where they wrap.

The loss byte of an acknowledgement is the share of packets lost over about the
last two seconds, in percent from 0 to 100 (more counts as 100). Only a hop that
sends the video as datagrams and repairs the loss itself adds it, also when it
is 0. Such a hop acknowledges a frame after the round trip and the queueing of
the link, without the time its repairs took. Without the byte the host takes
the stream to run over TCP all the way. A host that does not know the byte
ignores it and says nothing about `lossReports` in its hello, so the hop has to
show it heavy loss as delay.

Key frames carry their parameter sets (SPS and PPS, for H.265 VPS, SPS and
PPS) in front of the picture, and `config.codec` is the RFC 6381 string for
them: `avc1.PPCCLL` or `hvc1.1.6.L150.B0`. An H.265 string always starts with
`hvc1.`. No frame is reordered.

A `config` with another `display`, `width`, `height` or `codec` starts a new
coded sequence: the next video frame is a key frame, and nothing after it
refers to a frame before it. The viewer sets up a new decoder and drops what
it still held. This also happens without a `configure`, when the rate control
changes the picture's size or the host changes codec. A `config` that only
changes `input` or `fellBack` leaves the video as it is.

There are no periodic key frames: the transport is reliable, so other than
that one is only sent on a `keyframe` request, for a still screen too. A
decoder that starts in the middle skips frames until a key frame. Frames that
were already on their way can arrive before the one that was asked for.

Input events are JSON with `t`: `p` pointer (`x`, `y` as fractions of the
shown picture, `b` button mask: 1 primary, 2 secondary, 4 middle), `w` wheel
(`dx`, `dy` in pixels, DOM direction), `k` key (`code` as a DOM
`KeyboardEvent.code`, `down`), `t` text to type, `c` text to put on the
clipboard. For Command-C, set `copySelection: true` on the KeyC down event to
receive the newly copied text if the pasteboard changes within one second.
Older helpers ignore that field and still copy on the Mac. View-only sessions
cannot request it. Text and clipboard events above 64 KiB of UTF-8 are ignored.
An optional `n` numbers the event for latency measurement.

`unavailable.reason`: `screen_recording` (the switch is off; `displays` is
sent so a VNC viewer can still crop to one), `not_on_screen` (Linux stopped
drawing the session), `no_desktop_session`, `helper_missing`,
`helper_failed`, `unsupported_os`, `no_display`, `capture`, `capture_stopped`,
`encoder`, `recording_consent` (someone at the Mac declined the repeated
prompt). `detail` is the system's own words for `capture` and
`capture_stopped`.

`notice.notice`: `recording_consent`, while the repeated prompt is on the Mac's
screen.

## Rate control

The stream runs over TCP hops (ssh, usually a WebSocket after that), so a lost
packet shows up as delay and a frame sent too early waits in a socket buffer
where it cannot be dropped. When the last hop is over datagrams, the
acknowledgements report its loss. The host only encodes a frame when the viewer
can take it:

- The viewer acknowledges every frame. A frame's send to ack time, minus the
  lowest seen in the last ten seconds, is the queueing delay.
- Bytes sent and not yet acknowledged are capped at what the current bitrate
  carries in the base delay plus 120 ms. Over the cap, the newest captured
  picture waits and replaces any older one: late frames are skipped, not
  queued.
- Bitrate starts at 1.5 Mbit/s. The transfer of a large frame (24,000 bytes or
  more) measures the link: 70% of it lifts the rate (over datagrams by at most a
  quarter per frame), and 90% of it lowers the rate when the transfer took over
  150 ms. With an excess loss of 5% or more it does not lift the rate. The
  transfer is the delay without
  the round trip, and the round trip is only taken from frames sent with at
  most 3,000 bytes in flight, themselves included: a larger frame's delay
  holds its own transfer. When there was none in the last ten seconds, the
  round trip counts as 0 for lifting the rate and as the last known one for
  lowering it, or as 100 ms when none was ever measured. For lowering it over
  TCP, the round trip counts once for every round TCP needs: with A the bytes in
  flight when the frame was sent and W the window below, log2(A/W + 1) rounded
  up, and at least 1. The rate is the lower of two: the frame's bytes over the time
  since the previous acknowledgement, and all bytes in flight when it was sent
  over the time since then. A large frame whose transfer took 50 ms or less
  also counts as any other for the queueing delay; a slower one does not.
- While the queueing delay stays under 30 ms, the excess loss under 5% and at
  least 70% of the rate is in use, the rate grows by a quarter per step, and by 5% near
  the rate the link last failed to carry. Over 100 ms it drops to 75%, or to 85%
  of the rate at which bytes were acknowledged when that is lower, but never by
  more than half. That rate is taken over the last second, or over the time
  since something has been in flight without a pause, less the base delay, when
  that is shorter. It is left out when that time is 100 ms or less, or when less
  than half the rate was sent in it. For three seconds after a large frame
  measured the link, 90% of that measurement takes its place.
- Excess loss is the reported loss minus the link's own. Over 10% of it the
  queueing delay is not looked at: the rate drops to what got through, the bytes
  acknowledged in the last second times one minus the loss, when that is lower,
  but never by more than half. This happens no sooner than a second after any
  other drop, and acknowledgements of large frames count for it too. Three
  seconds after such a drop, which is also the earliest for the next one, the
  loss is compared: when it is still over half of what it was, a lower rate does
  not cure it. It becomes the link's own loss, up to 15%, and the rate goes back
  to what it was before the drop, or to the ceiling when the picture has become
  smaller since. The own loss starts at 0 and follows a lower loss down by one
  percentage point per second: the share is taken over few packets, so it swings.
- TCP goes back to about ten packets when it rests and doubles that every round
  trip, so on a long link the first large change after a rest arrives in bursts
  with a still picture between them. The host keeps an estimate W of that
  window. It starts at 14,000 bytes, grows by the bytes of an acknowledged frame
  that was sent with more than W/2 in flight (itself included), and halves, down
  to 14,000, for every base delay plus 200 ms in which it did not grow. The
  encoder's bitrate and the size of a large change are held to what that window
  sends in 200 ms, W * (2^(0.2/base delay) - 1), when that is below the rate,
  with 50 ms for an unknown base delay. The frame rate and the picture's size
  still follow the rate itself. None of this applies over datagrams.
- When the bitrate is too low for the size, the frame rate steps down
  (60, 30, 20, 15, 10), then the picture (1, 0.75, 0.5). Neither happens before
  the rate was lowered for the first time: a screen with little on it never
  measures the link, so its low rate says nothing about it. A picture that stands
  still for half a second goes back to full size at once, unless the size
  changed less than a second ago. A viewer whose decoder queue grows gets a lower
  frame rate.
- A change that is too large for the link (a new page, a switched window) is
  encoded coarsely, so that it arrives within about a fifth of a second. The
  encoder gets a finest quantizer: 20, or with E the changed pixels times 0.175
  bytes over what the rate carries in 200 ms, 22 + 7 * log2(E) rounded down and
  at most 42 when E is over 1.
- In a scroll or a video such changes keep coming, and a frame that takes long
  makes the next one large as well, because the content has moved further than
  the encoder looks. With M what the rate carries in 80 ms, every new picture
  that is not a key frame says what quantizer it needed: the one it was given
  plus 7 * log2(its bytes / M) rounded up. When that is above the quantizer of
  the rule before, it is held for a second, up to 51, and replaces an earlier
  one that is still held, which it lowers by at most 1. While one is held, it is
  the least for every change of which the pixels times 0.175 bytes exceed M.
- When the picture stops changing for 100 ms, it is encoded again at 10 to 30
  frames a second until that adds nothing: five repeats in a row that count as
  settled. With P the pixels of the encoded picture, a repeat counts when it is
  under P/6000 bytes, or when it is at most 10% larger than the one before and
  either under P/1200, or under P/300 and at least 90% of the one before. Any
  other repeat starts the count again. Refining also ends once the repeats add
  up to P/2 bytes. It starts over with every frame that is not a repeat, key
  frames of a still screen included.
- A picture the encoder dropped is encoded again, unless a newer one went to
  the encoder since. A dropped key frame is owed for the newest picture.

The repeats and key frames run with an encoder bitrate of 30 Mbit/s. The coarse
quantizer bounds the size of a key frame, and the repeats are paced by the
acknowledgements alone. The low-latency encoder pays for a frame over its
budget by sending almost empty frames, or none, for as long as the excess
lasts. Held to the link's rate it does that right after a large change, and a
stop rule that looks at sizes then leaves blocks of the coarse picture on the
screen until something redraws them.

`DesktopStreamCore` holds the framing and the controller; `swift test` in
`desktop-helper/` runs them against a simulated link.
