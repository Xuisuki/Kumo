import AppKit
import SwiftUI

/// Renders and caches crisp Apple HIG template icons (`18x18pt`) of the Kumo cloud-cat mascot.
enum MenuBarIcon {
    enum State: Hashable {
        case mounted
        case standby
        case syncing
        case reconnecting
        case offline
    }

    @MainActor
    private static var cache: [State: NSImage] = [:]

    @MainActor
    static func image(for state: State) -> NSImage {
        if let hit = cache[state] {
            return hit
        }
        let img = render(state: state)
        cache[state] = img
        return img
    }

    @MainActor
    private static func render(state: State) -> NSImage {
        let size = NSSize(width: 18, height: 18)
        let img = NSImage(size: size, flipped: false) { _ in
            NSColor.black.setStroke()
            NSColor.black.setFill()

            // Kumo cloud-cat silhouette: rounded cat ears on top + fluffy 3-lobe cloud base
            let body = NSBezierPath()
            // Start at left ear tip
            body.move(to: NSPoint(x: 4.5, y: 15.6))
            // Inner curve between left ear and right ear
            body.curve(
                to: NSPoint(x: 7.5, y: 13.7),
                controlPoint1: NSPoint(x: 5.5, y: 15.6),
                controlPoint2: NSPoint(x: 6.7, y: 14.3)
            )
            body.curve(
                to: NSPoint(x: 10.5, y: 13.7),
                controlPoint1: NSPoint(x: 8.5, y: 14.1),
                controlPoint2: NSPoint(x: 9.5, y: 14.1)
            )
            // Right ear tip
            body.curve(
                to: NSPoint(x: 13.5, y: 15.6),
                controlPoint1: NSPoint(x: 11.3, y: 14.3),
                controlPoint2: NSPoint(x: 12.5, y: 15.6)
            )
            // Right side down to right cloud puff
            body.curve(
                to: NSPoint(x: 15.0, y: 9.5),
                controlPoint1: NSPoint(x: 14.7, y: 15.3),
                controlPoint2: NSPoint(x: 14.7, y: 11.6)
            )
            body.curve(
                to: NSPoint(x: 14.3, y: 5.0),
                controlPoint1: NSPoint(x: 16.9, y: 8.4),
                controlPoint2: NSPoint(x: 16.7, y: 5.2)
            )
            // Right bottom cloud scallop -> center scallop -> left scallop
            body.curve(
                to: NSPoint(x: 11.2, y: 3.4),
                controlPoint1: NSPoint(x: 13.8, y: 3.6),
                controlPoint2: NSPoint(x: 12.3, y: 3.0)
            )
            body.curve(
                to: NSPoint(x: 6.8, y: 3.4),
                controlPoint1: NSPoint(x: 10.0, y: 1.9),
                controlPoint2: NSPoint(x: 8.0, y: 1.9)
            )
            body.curve(
                to: NSPoint(x: 3.7, y: 5.0),
                controlPoint1: NSPoint(x: 5.7, y: 3.0),
                controlPoint2: NSPoint(x: 4.2, y: 3.6)
            )
            // Left puff up to left ear
            body.curve(
                to: NSPoint(x: 3.0, y: 9.5),
                controlPoint1: NSPoint(x: 1.3, y: 5.2),
                controlPoint2: NSPoint(x: 1.1, y: 8.4)
            )
            body.curve(
                to: NSPoint(x: 4.5, y: 15.6),
                controlPoint1: NSPoint(x: 3.3, y: 11.6),
                controlPoint2: NSPoint(x: 3.3, y: 15.3)
            )
            body.close()

            switch state {
            case .mounted, .syncing:
                body.fill()
                // Expressive tilted oval eyes cut out cleanly
                NSGraphicsContext.saveGraphicsState()
                NSGraphicsContext.current?.compositingOperation = .clear
                let leftEye = NSBezierPath(ovalIn: NSRect(x: 5.6, y: 7.4, width: 2.1, height: 3.0))
                let rightEye = NSBezierPath(ovalIn: NSRect(x: 10.3, y: 7.4, width: 2.1, height: 3.0))
                leftEye.fill()
                rightEye.fill()
                NSGraphicsContext.restoreGraphicsState()

            case .standby:
                body.lineWidth = 1.35
                body.lineJoinStyle = .round
                body.stroke()
                NSBezierPath(ovalIn: NSRect(x: 6.0, y: 7.7, width: 1.7, height: 2.3)).fill()
                NSBezierPath(ovalIn: NSRect(x: 10.3, y: 7.7, width: 1.7, height: 2.3)).fill()

            case .reconnecting:
                body.lineWidth = 1.3
                body.lineJoinStyle = .round
                body.setLineDash([2.3, 1.7], count: 2, phase: 0)
                body.stroke()
                NSBezierPath(ovalIn: NSRect(x: 6.1, y: 7.9, width: 1.6, height: 2.0)).fill()
                NSBezierPath(ovalIn: NSRect(x: 10.3, y: 7.9, width: 1.6, height: 2.0)).fill()

            case .offline:
                body.lineWidth = 1.25
                body.lineJoinStyle = .round
                body.setLineDash([2.0, 1.8], count: 2, phase: 0)
                body.stroke()
                // Sleeping closed-eye arcs when offline
                let lSleep = NSBezierPath()
                lSleep.move(to: NSPoint(x: 5.8, y: 8.8))
                lSleep.curve(to: NSPoint(x: 7.8, y: 8.8), controlPoint1: NSPoint(x: 6.3, y: 8.0), controlPoint2: NSPoint(x: 7.3, y: 8.0))
                lSleep.lineWidth = 1.15
                lSleep.lineCapStyle = .round
                lSleep.stroke()

                let rSleep = NSBezierPath()
                rSleep.move(to: NSPoint(x: 10.2, y: 8.8))
                rSleep.curve(to: NSPoint(x: 12.2, y: 8.8), controlPoint1: NSPoint(x: 10.7, y: 8.0), controlPoint2: NSPoint(x: 11.7, y: 8.0))
                rSleep.lineWidth = 1.15
                rSleep.lineCapStyle = .round
                rSleep.stroke()
            }

            if state == .syncing || state == .reconnecting {
                let badge = NSRect(x: 14.3, y: 13.8, width: 3.1, height: 3.1)
                NSBezierPath(ovalIn: badge).fill()
            }

            return true
        }
        img.isTemplate = true
        return img
    }
}
