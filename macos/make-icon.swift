// Draws the placeholder app icon (two screens joined by a seam) and writes
// an .iconset. Usage: swift make-icon.swift <out.iconset>
import AppKit

func render(_ px: Int) -> Data {
    let s = CGFloat(px)
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
                               samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                               colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let tile = NSRect(x: s * 0.06, y: s * 0.06, width: s * 0.88, height: s * 0.88)
    let path = NSBezierPath(roundedRect: tile, xRadius: s * 0.2, yRadius: s * 0.2)
    NSGradient(starting: NSColor(red: 0.16, green: 0.22, blue: 0.36, alpha: 1),
               ending: NSColor(red: 0.07, green: 0.09, blue: 0.16, alpha: 1))!.draw(in: path, angle: -90)
    NSColor.white.setFill()
    let w = s * 0.3, h = s * 0.36, y = s * 0.32
    NSBezierPath(roundedRect: NSRect(x: s * 0.17, y: y, width: w, height: h), xRadius: s * 0.03, yRadius: s * 0.03).fill()
    NSBezierPath(roundedRect: NSRect(x: s * 0.53, y: y, width: w, height: h), xRadius: s * 0.03, yRadius: s * 0.03).fill()
    NSColor(red: 0.35, green: 0.8, blue: 1, alpha: 1).setFill()
    NSBezierPath(roundedRect: NSRect(x: s * 0.485, y: s * 0.26, width: s * 0.03, height: s * 0.48), xRadius: s * 0.015, yRadius: s * 0.015).fill()
    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])!
}

let out = CommandLine.arguments[1]
try FileManager.default.createDirectory(atPath: out, withIntermediateDirectories: true)
for base in [16, 32, 128, 256, 512] {
    try render(base).write(to: URL(fileURLWithPath: "\(out)/icon_\(base)x\(base).png"))
    try render(base * 2).write(to: URL(fileURLWithPath: "\(out)/icon_\(base)x\(base)@2x.png"))
}
