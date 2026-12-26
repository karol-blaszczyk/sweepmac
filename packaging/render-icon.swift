// Render an SVG master to a PNG. Run it by hand after editing the artwork:
//   swift packaging/render-icon.swift assets/app/icon.svg assets/app/icon-1024.png 1024
//   (icon-256.png at 256, assets/tray/tray-template-18{,@2x,@3x}.png at 18, 36, 54)
import AppKit

let args = CommandLine.arguments
guard args.count == 4, let px = Int(args[3]), let image = NSImage(contentsOfFile: args[1]),
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
        bytesPerRow: 0, bitsPerPixel: 0)
else {
    print("usage: render-icon.swift <in.svg> <out.png> <pixels>")
    exit(2)
}
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
image.draw(in: NSRect(x: 0, y: 0, width: px, height: px))
try rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: args[2]))
