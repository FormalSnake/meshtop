import AppKit
import CoreGraphics
import DesktopStreamCore

struct HostDisplay {
  let id: CGDirectDisplayID
  let info: DisplayInfo
  var bounds: CGRect { CGRect(x: info.x, y: info.y, width: info.width, height: info.height) }
}

enum Displays {
  private static let allModes = [kCGDisplayShowDuplicateLowResolutionModes: kCFBooleanTrue] as CFDictionary

  /// Every display the desktop extends onto, the main one first. A mirror of another display is
  /// left out: it shows the same picture.
  static func list() -> [HostDisplay] {
    var count: UInt32 = 0
    // Online, not active: a headless Mac's display is asleep and still the one to show.
    CGGetOnlineDisplayList(0, nil, &count)
    var ids = [CGDirectDisplayID](repeating: 0, count: Int(count))
    CGGetOnlineDisplayList(count, &ids, &count)
    var names: [CGDirectDisplayID: String] = [:]
    for screen in NSScreen.screens {
      if let number = screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber {
        names[number.uint32Value] = screen.localizedName
      }
    }
    let main = CGMainDisplayID()
    let displays = ids.prefix(Int(count)).compactMap { id -> HostDisplay? in
      guard CGDisplayMirrorsDisplay(id) == kCGNullDirectDisplay, let mode = CGDisplayCopyDisplayMode(id) else {
        return nil
      }
      let bounds = CGDisplayBounds(id)
      return HostDisplay(
        id: id,
        info: DisplayInfo(
          id: stableName(id), name: names[id] ?? "Display \(id)", main: id == main,
          x: Int(bounds.origin.x), y: Int(bounds.origin.y), width: Int(bounds.width), height: Int(bounds.height),
          pixelWidth: mode.pixelWidth, pixelHeight: mode.pixelHeight, modes: modes(of: id, current: mode)))
    }
    return displays.sorted { $0.info.main && !$1.info.main }
  }

  /// Two displays that do not exist, the second left of and above the first, for runs with the
  /// drawn source: enough to exercise choosing a display on a Mac that has one.
  static func synthetic() -> [HostDisplay] {
    let display = { (id: CGDirectDisplayID, main: Bool, x: Int, y: Int, width: Int, height: Int, density: Int) in
      HostDisplay(
        id: id,
        info: DisplayInfo(
          id: "synthetic-\(id)", name: "Synthetic \(id)", main: main, x: x, y: y, width: width, height: height,
          pixelWidth: width * density, pixelHeight: height * density, modes: []))
    }
    return [display(1, true, 0, 0, 1600, 1200, 2), display(2, false, -1280, -120, 1280, 800, 1)]
  }

  /// A display's id changes when it is plugged in again; its UUID does not.
  private static func stableName(_ id: CGDirectDisplayID) -> String {
    guard let uuid = CGDisplayCreateUUIDFromDisplayID(id)?.takeRetainedValue() else { return String(id) }
    return CFUUIDCreateString(nil, uuid) as String
  }

  private static func usableModes(of id: CGDirectDisplayID) -> [CGDisplayMode] {
    ((CGDisplayCopyAllDisplayModes(id, allModes) as? [CGDisplayMode]) ?? []).filter { $0.isUsableForDesktopGUI() }
  }

  /// One entry per desktop size, in its sharpest variant.
  private static func modes(of id: CGDirectDisplayID, current: CGDisplayMode) -> [DisplayMode] {
    var best: [String: CGDisplayMode] = [:]
    for mode in usableModes(of: id) {
      let key = "\(mode.width)x\(mode.height)"
      if let known = best[key], known.pixelWidth >= mode.pixelWidth { continue }
      best[key] = mode
    }
    return best.values
      .sorted { ($0.width, $0.height) > ($1.width, $1.height) }
      .map {
        DisplayMode(
          width: $0.width, height: $0.height, pixelWidth: $0.pixelWidth, pixelHeight: $0.pixelHeight,
          current: $0.width == current.width && $0.height == current.height)
      }
  }

  /// Switches the display for as long as this process lives; macOS restores the mode from the
  /// Displays settings when it exits.
  static func setMode(_ id: CGDirectDisplayID, width: Int, height: Int) -> Bool {
    let candidates = usableModes(of: id).filter { $0.width == width && $0.height == height }
    guard
      let mode = candidates.max(by: { ($0.pixelWidth, $0.refreshRate) < ($1.pixelWidth, $1.refreshRate) })
    else { return false }
    if let current = CGDisplayCopyDisplayMode(id), current.width == width, current.height == height,
      current.pixelWidth == mode.pixelWidth
    {
      return true
    }
    return CGDisplaySetDisplayMode(id, mode, nil) == .success
  }
}

/// Display modes are global. The first requester holds the mode until it leaves or releases it.
enum DisplayModes {
  private struct Lease {
    let original: CGDisplayMode
    var requests: [(viewer: UUID, mode: Configure.Mode)] = []
  }

  private static let queue = DispatchQueue(label: "meshtop.desktop.modes")
  private static var leases: [CGDirectDisplayID: Lease] = [:]

  @discardableResult
  static func update(viewer: UUID, display: CGDirectDisplayID? = nil, mode: Configure.Mode? = nil) -> Bool {
    queue.sync {
      var changed = false
      for id in Array(leases.keys) where id != display || mode == nil {
        guard var lease = leases[id], let index = lease.requests.firstIndex(where: { $0.viewer == viewer }) else {
          continue
        }
        lease.requests.remove(at: index)
        if let next = lease.requests.first {
          leases[id] = lease
          if index == 0 { changed = Displays.setMode(id, width: next.mode.width, height: next.mode.height) }
        } else {
          leases[id] = nil
          changed = CGDisplaySetDisplayMode(id, lease.original, nil) == .success
        }
      }
      guard let display, let mode, let current = CGDisplayCopyDisplayMode(display) else { return changed }
      var lease = leases[display] ?? Lease(original: current)
      if let index = lease.requests.firstIndex(where: { $0.viewer == viewer }) {
        lease.requests[index].mode = mode
      } else {
        lease.requests.append((viewer, mode))
      }
      leases[display] = lease
      guard lease.requests.first?.viewer == viewer,
        current.width != mode.width || current.height != mode.height else { return changed }
      return Displays.setMode(display, width: mode.width, height: mode.height) || changed
    }
  }

  static func restore() {
    queue.sync {
      for (id, lease) in leases { CGDisplaySetDisplayMode(id, lease.original, nil) }
      leases.removeAll()
    }
  }
}
