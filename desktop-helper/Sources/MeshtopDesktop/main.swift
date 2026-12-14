import AppKit

@_silgen_name("launch_activate_socket")
private func launch_activate_socket(
  _ name: UnsafePointer<CChar>, _ fds: UnsafeMutablePointer<UnsafeMutablePointer<CInt>?>,
  _ count: UnsafeMutablePointer<Int>
) -> CInt

/// Accepts viewers on a unix socket and leaves once the last one is gone, so nothing captures
/// the screen while nobody watches.
final class Server {
  private let synthetic: Bool
  private let state = DispatchQueue(label: "meshtop.desktop.server")
  private var sessions = 0

  init(synthetic: Bool) {
    self.synthetic = synthetic
  }

  func serve(listener: CInt) {
    Thread.detachNewThread {
      while true {
        let fd = accept(listener, nil, nil)
        if fd < 0 {
          if errno == EINTR { continue }
          exit(1)
        }
        var uid: uid_t = 0
        var gid: gid_t = 0
        // The socket's mode already keeps other accounts out; this holds if it is ever loosened.
        guard getpeereid(fd, &uid, &gid) == 0, uid == getuid() else {
          close(fd)
          continue
        }
        var on: CInt = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<CInt>.size))
        self.state.sync { self.sessions += 1 }
        Session(fd: fd, synthetic: self.synthetic) { self.ended() }.start()
      }
    }
  }

  private func ended() {
    state.async {
      self.sessions -= 1
      self.state.asyncAfter(deadline: .now() + 3) {
        if self.sessions == 0 { exit(0) }
      }
    }
  }

  /// launchd starts the helper for a connection; one that never becomes a session ends it too.
  func leaveIfUnused(after seconds: Double) {
    state.asyncAfter(deadline: .now() + seconds) {
      if self.sessions == 0 { exit(0) }
    }
  }
}

private func listen(at path: String) -> CInt {
  let fd = socket(AF_UNIX, SOCK_STREAM, 0)
  var address = sockaddr_un()
  address.sun_family = sa_family_t(AF_UNIX)
  let capacity = MemoryLayout.size(ofValue: address.sun_path)
  guard fd >= 0, path.utf8.count < capacity else {
    fputs("cannot listen at \(path)\n", stderr)
    exit(64)
  }
  withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: path.utf8) }
  unlink(path)
  let previous = umask(0o177)
  let bound = withUnsafePointer(to: &address) {
    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
  }
  umask(previous)
  guard bound == 0, listen(fd, 8) == 0 else {
    fputs("cannot listen at \(path)\n", stderr)
    exit(64)
  }
  return fd
}

signal(SIGPIPE, SIG_IGN)
if let index = CommandLine.arguments.firstIndex(of: "--report-access"), index + 1 < CommandLine.arguments.count {
  // For `meshtop desktop setup`: macOS answers about these switches only to the app they belong to.
  let state = "{\"screen\":\(CGPreflightScreenCaptureAccess()),\"input\":\(CGPreflightPostEventAccess())}\n"
  try? state.write(toFile: CommandLine.arguments[index + 1], atomically: true, encoding: .utf8)
  exit(0)
}
if CommandLine.arguments.contains("--request-access") {
  // Run once through `meshtop desktop setup`: lists the app under both privacy switches so a
  // person can turn them on in one visit instead of meeting the prompts mid-session.
  if !CGPreflightScreenCaptureAccess() { CGRequestScreenCaptureAccess() }
  if !CGPreflightPostEventAccess() { CGRequestPostEventAccess() }
  Thread.sleep(forTimeInterval: 1)
  exit(0)
}
let synthetic = ProcessInfo.processInfo.environment["MESHTOP_DESKTOP_SOURCE"] == "synthetic"
atexit { DisplayModes.restore() }
// launchd stops the helper with SIGTERM (logout, unload), which skips atexit on its own.
signal(SIGTERM, SIG_IGN)
let terminated = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
terminated.setEventHandler { exit(0) }
terminated.resume()
let server = Server(synthetic: synthetic)
let arguments = CommandLine.arguments
// A socket of the caller's choosing is for measuring with the drawn desktop; the real screen is
// only served on the socket launchd holds.
if synthetic, let index = arguments.firstIndex(of: "--listen"), index + 1 < arguments.count {
  server.serve(listener: listen(at: arguments[index + 1]))
} else {
  var fds: UnsafeMutablePointer<CInt>?
  var count = 0
  guard launch_activate_socket("Listener", &fds, &count) == 0, let fds, count > 0 else {
    fputs("Meshtop Desktop is started by launchd; see meshtop desktop stream.\n", stderr)
    exit(64)
  }
  for index in 0..<count { server.serve(listener: fds[index]) }
  free(fds)
  server.leaveIfUnused(after: 15)
}
NSApplication.shared.setActivationPolicy(.accessory)
NSApplication.shared.run()
