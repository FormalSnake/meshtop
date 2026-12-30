import AppKit
import CoreGraphics
import DesktopStreamCore

/// Posts pointer and keyboard events into this account's session.
final class InputInjector {
  private let source = CGEventSource(stateID: .combinedSessionState)
  private var buttons = 0
  private var flags: CGEventFlags = []
  private var heldKeys: Set<CGKeyCode> = []
  private var position = CGPoint.zero
  private var lastClick: (at: Double, point: CGPoint, button: Int, count: Int64) = (0, .zero, 0, 0)

  private static let buttonKinds: [(bit: Int, button: CGMouseButton, down: CGEventType, up: CGEventType, drag: CGEventType)] = [
    (1, .left, .leftMouseDown, .leftMouseUp, .leftMouseDragged),
    (2, .right, .rightMouseDown, .rightMouseUp, .rightMouseDragged),
    (4, .center, .otherMouseDown, .otherMouseUp, .otherMouseDragged),
  ]

  func pointer(at point: CGPoint, buttons next: Int, now: Double) {
    position = point
    var changed = false
    for kind in InputInjector.buttonKinds where (next ^ buttons) & kind.bit != 0 {
      changed = true
      let down = next & kind.bit != 0
      if down {
        let repeated =
          lastClick.button == kind.bit && now - lastClick.at < 0.4
          && hypot(point.x - lastClick.point.x, point.y - lastClick.point.y) < 5
        lastClick = (now, point, kind.bit, repeated ? lastClick.count + 1 : 1)
      }
      post(mouse: down ? kind.down : kind.up, button: kind.button, clicks: lastClick.count)
    }
    buttons = next
    if changed { return }
    let held = InputInjector.buttonKinds.first { buttons & $0.bit != 0 }
    post(mouse: held?.drag ?? .mouseMoved, button: held?.button ?? .left, clicks: 0)
  }

  private func post(mouse type: CGEventType, button: CGMouseButton, clicks: Int64) {
    guard let event = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: position, mouseButton: button)
    else { return }
    event.flags = flags
    if clicks > 0 { event.setIntegerValueField(.mouseEventClickState, value: clicks) }
    event.post(tap: .cgSessionEventTap)
  }

  func wheel(deltaX: Double, deltaY: Double) {
    // A DOM wheel delta is positive when the content moves up; Quartz counts the other way.
    guard
      let event = CGEvent(
        scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2, wheel1: InputEvent.wheelDelta(deltaY),
        wheel2: InputEvent.wheelDelta(deltaX),
        wheel3: 0)
    else { return }
    event.flags = flags
    event.post(tap: .cgSessionEventTap)
  }

  var commandDown: Bool { flags.contains(.maskCommand) }

  func key(code: String, down: Bool) {
    guard let key = keyCodes[code] else { return }
    if let modifier = modifierFlags[code] {
      if code == "CapsLock" {
        if down { flags.formSymmetricDifference(modifier) }
      } else if down {
        flags.insert(modifier)
      } else {
        flags.remove(modifier)
      }
    }
    if down { heldKeys.insert(key) } else { heldKeys.remove(key) }
    post(key: key, down: down)
  }

  private func post(key: CGKeyCode, down: Bool) {
    guard let event = CGEvent(keyboardEventSource: source, virtualKey: key, keyDown: down) else { return }
    event.flags = flags
    event.post(tap: .cgSessionEventTap)
  }

  /// Types text that has no key code, such as what a phone's keyboard composes.
  func type(_ text: String) {
    for character in text {
      switch character {
      case "\n", "\r":
        post(key: 36, down: true)
        post(key: 36, down: false)
      case "\t":
        post(key: 48, down: true)
        post(key: 48, down: false)
      default:
        let units = Array(String(character).utf16)
        for down in [true, false] {
          guard let event = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: down) else { continue }
          event.flags = []
          event.keyboardSetUnicodeString(stringLength: units.count, unicodeString: units)
          event.post(tap: .cgSessionEventTap)
        }
      }
    }
  }

  func setClipboard(_ text: String) {
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(text, forType: .string)
  }

  /// Lets go of everything still held, so a session that ends mid-drag leaves nothing stuck.
  func releaseAll() {
    for kind in InputInjector.buttonKinds where buttons & kind.bit != 0 {
      post(mouse: kind.up, button: kind.button, clicks: 1)
    }
    buttons = 0
    flags = []
    for key in heldKeys { post(key: key, down: false) }
    heldKeys = []
  }
}

private let modifierFlags: [String: CGEventFlags] = [
  "ShiftLeft": .maskShift, "ShiftRight": .maskShift,
  "ControlLeft": .maskControl, "ControlRight": .maskControl,
  "AltLeft": .maskAlternate, "AltRight": .maskAlternate,
  "MetaLeft": .maskCommand, "MetaRight": .maskCommand,
  "CapsLock": .maskAlphaShift,
]

/// DOM `KeyboardEvent.code` to the virtual key codes of HIToolbox/Events.h.
private let keyCodes: [String: CGKeyCode] = [
  "KeyA": 0, "KeyS": 1, "KeyD": 2, "KeyF": 3, "KeyH": 4, "KeyG": 5, "KeyZ": 6, "KeyX": 7, "KeyC": 8, "KeyV": 9,
  "IntlBackslash": 10, "KeyB": 11, "KeyQ": 12, "KeyW": 13, "KeyE": 14, "KeyR": 15, "KeyY": 16, "KeyT": 17,
  "Digit1": 18, "Digit2": 19, "Digit3": 20, "Digit4": 21, "Digit6": 22, "Digit5": 23, "Equal": 24, "Digit9": 25,
  "Digit7": 26, "Minus": 27, "Digit8": 28, "Digit0": 29, "BracketRight": 30, "KeyO": 31, "KeyU": 32,
  "BracketLeft": 33, "KeyI": 34, "KeyP": 35, "Enter": 36, "KeyL": 37, "KeyJ": 38, "Quote": 39, "KeyK": 40,
  "Semicolon": 41, "Backslash": 42, "Comma": 43, "Slash": 44, "KeyN": 45, "KeyM": 46, "Period": 47, "Tab": 48,
  "Space": 49, "Backquote": 50, "Backspace": 51, "Escape": 53, "MetaRight": 54, "MetaLeft": 55, "ShiftLeft": 56,
  "CapsLock": 57, "AltLeft": 58, "ControlLeft": 59, "ShiftRight": 60, "AltRight": 61, "ControlRight": 62,
  "F17": 64, "NumpadDecimal": 65, "NumpadMultiply": 67, "NumpadAdd": 69, "NumLock": 71, "NumpadDivide": 75,
  "NumpadEnter": 76, "NumpadSubtract": 78, "F18": 79, "F19": 80, "NumpadEqual": 81, "Numpad0": 82, "Numpad1": 83,
  "Numpad2": 84, "Numpad3": 85, "Numpad4": 86, "Numpad5": 87, "Numpad6": 88, "Numpad7": 89, "F20": 90,
  "Numpad8": 91, "Numpad9": 92, "F5": 96, "F6": 97, "F7": 98, "F3": 99, "F8": 100, "F9": 101, "F11": 103,
  "F13": 105, "F16": 106, "F14": 107, "F10": 109, "F12": 111, "F15": 113, "Insert": 114, "Home": 115,
  "PageUp": 116, "Delete": 117, "F4": 118, "End": 119, "F2": 120, "PageDown": 121, "F1": 122, "ArrowLeft": 123,
  "ArrowRight": 124, "ArrowDown": 125, "ArrowUp": 126,
]
