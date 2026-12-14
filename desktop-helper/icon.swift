// Draws the app icon: a screen with a play mark, so the entry in System Settings is recognisable.
import AppKit

let size = 1024.0
let image = NSImage(size: NSSize(width: size, height: size))
image.lockFocus()
let inset = size * 0.1
let tile = NSBezierPath(
  roundedRect: NSRect(x: inset, y: inset, width: size - inset * 2, height: size - inset * 2),
  xRadius: size * 0.18, yRadius: size * 0.18)
NSGradient(colors: [NSColor(red: 0.13, green: 0.17, blue: 0.27, alpha: 1), NSColor(red: 0.05, green: 0.07, blue: 0.12, alpha: 1)])!
  .draw(in: tile, angle: -90)
let screen = NSBezierPath(
  roundedRect: NSRect(x: size * 0.24, y: size * 0.36, width: size * 0.52, height: size * 0.36),
  xRadius: size * 0.03, yRadius: size * 0.03)
NSColor(red: 0.42, green: 0.82, blue: 0.75, alpha: 1).setStroke()
screen.lineWidth = size * 0.035
screen.stroke()
let stand = NSBezierPath()
stand.move(to: NSPoint(x: size * 0.4, y: size * 0.27))
stand.line(to: NSPoint(x: size * 0.6, y: size * 0.27))
stand.lineWidth = size * 0.035
stand.lineCapStyle = .round
stand.stroke()
let play = NSBezierPath()
play.move(to: NSPoint(x: size * 0.46, y: size * 0.47))
play.line(to: NSPoint(x: size * 0.46, y: size * 0.61))
play.line(to: NSPoint(x: size * 0.57, y: size * 0.54))
play.close()
NSColor(red: 0.42, green: 0.82, blue: 0.75, alpha: 1).setFill()
play.fill()
image.unlockFocus()
let bitmap = NSBitmapImageRep(data: image.tiffRepresentation!)!
try! bitmap.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
