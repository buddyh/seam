// Two displays, one pointer. Draw in 1024-unit coordinates at each iconset size.
// Usage: swift make-icon.swift <out.iconset>
import AppKit

func color(_ rgb: Int, _ alpha: CGFloat = 1) -> NSColor {
    NSColor(srgbRed: CGFloat(rgb >> 16 & 255) / 255, green: CGFloat(rgb >> 8 & 255) / 255,
            blue: CGFloat(rgb & 255) / 255, alpha: alpha)
}

func tile() -> NSBezierPath {
    let path = NSBezierPath()
    func coordinate(_ n: Double) -> CGFloat {
        512 + (n < 0 ? -412 : 412) * pow(abs(n), 0.4)
    }
    for i in 0..<400 {
        let angle = Double(i) * .pi / 200
        let point = NSPoint(x: coordinate(cos(angle)), y: coordinate(sin(angle)))
        if i == 0 { path.move(to: point) } else { path.line(to: point) }
    }
    path.close()
    return path
}

func render(_ px: Int) -> Data {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
                               samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                               colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    defer { NSGraphicsContext.restoreGraphicsState() }
    let context = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = context
    let scale = CGFloat(px) / 1024
    context.cgContext.scaleBy(x: scale, y: scale)
    let base = tile()
    let navy = color(0x0b152b)
    NSGraphicsContext.saveGraphicsState()
    context.cgContext.setShadow(offset: CGSize(width: 0, height: -14 * scale),
                                blur: 20 * scale, color: color(0x000916, 0.30).cgColor)
    navy.setFill()
    base.fill()
    NSGraphicsContext.restoreGraphicsState()
    NSGradient(starting: color(0x354c73), ending: navy)!.draw(in: base, angle: -90)
    if px >= 64 {
        base.lineWidth = 4
        color(0xffffff, 0.24).setStroke()
        base.stroke()
    }

    let gap: CGFloat = px <= 32 ? 54 : 32
    for left in [true, false] {
        let frame = NSRect(x: left ? 174 : 512 + gap / 2, y: 296, width: 338 - gap / 2, height: 432)
        let screen = NSBezierPath(roundedRect: frame, xRadius: 46, yRadius: 46)
        NSGradient(starting: color(left ? 0x9cdeff : 0xaaffe4),
                   ending: color(left ? 0x3064ec : 0x06accd))!.draw(in: screen, angle: -78)
        if px >= 64 {
            // A single horizon continues through the gap between displays.
            NSGraphicsContext.saveGraphicsState()
            screen.addClip()
            let horizon = NSBezierPath()
            horizon.move(to: NSPoint(x: 140, y: 408))
            horizon.curve(to: NSPoint(x: 895, y: 553), controlPoint1: NSPoint(x: 373, y: 718),
                          controlPoint2: NSPoint(x: 519, y: 276))
            horizon.line(to: NSPoint(x: 895, y: 248))
            horizon.line(to: NSPoint(x: 140, y: 248))
            horizon.close()
            NSGradient(starting: color(0xffffff, 0.37), ending: color(0xffffff, 0))!.draw(in: horizon, angle: -82)
            NSGraphicsContext.restoreGraphicsState()
            screen.lineWidth = 5
            color(0xffffff, 0.55).setStroke()
            screen.stroke()
        }
    }

    let pointer = NSBezierPath()
    pointer.move(to: NSPoint(x: 388, y: 662))
    for (x, y) in [(411, 317), (500, 402), (586, 257), (665, 304), (580, 449), (709, 465)] {
        pointer.line(to: NSPoint(x: x, y: y))
    }
    pointer.close()
    pointer.lineJoinStyle = .round
    pointer.lineWidth = px <= 32 ? 76 : 48
    navy.setStroke()
    pointer.stroke()
    NSColor.white.setFill()
    pointer.fill()
    return rep.representation(using: .png, properties: [:])!
}

let out = CommandLine.arguments[1]
try FileManager.default.createDirectory(atPath: out, withIntermediateDirectories: true)
for base in [16, 32, 128, 256, 512] {
    try render(base).write(to: URL(fileURLWithPath: "\(out)/icon_\(base)x\(base).png"))
    try render(base * 2).write(to: URL(fileURLWithPath: "\(out)/icon_\(base)x\(base)@2x.png"))
}
