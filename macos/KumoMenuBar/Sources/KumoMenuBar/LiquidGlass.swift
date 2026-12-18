import AppKit
import SwiftUI

/// Kumo iOS 27 / macOS 27 Liquid Glass color palette & translucent vibrancy controls.
enum KumoPalette {
    static let lavender = Color(red: 0.79, green: 0.67, blue: 1.00)
    static let periwinkle = Color(red: 0.56, green: 0.45, blue: 1.00)
    static let violet = Color(red: 0.46, green: 0.33, blue: 0.96)
    static let mint = Color(red: 0.22, green: 0.84, blue: 0.60)
    static let amber = Color(red: 1.00, green: 0.67, blue: 0.24)
    static let coral = Color(red: 1.00, green: 0.38, blue: 0.45)
}

/// Single-pass macOS behind-window translucent vibrancy surface (matching ai-split).
/// Configures `NSWindow` once for transparent, lightly blurred HUD glass at 120 FPS.
struct KumoWindowBridge: NSViewRepresentable {
    var material: NSVisualEffectView.Material = .hudWindow
    var configureWindow: Bool = true

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> NSVisualEffectView {
        let view = NSVisualEffectView()
        view.material = material
        view.blendingMode = .behindWindow
        view.state = .active
        if configureWindow {
            DispatchQueue.main.async { [weak view, weak coord = context.coordinator] in
                coord?.configureOnce(view?.window)
            }
        }
        return view
    }

    func updateNSView(_ nsView: NSVisualEffectView, context: Context) {
        if nsView.material != material {
            nsView.material = material
        }
        if configureWindow, !context.coordinator.didConfigure, let win = nsView.window {
            context.coordinator.configureOnce(win)
        }
    }

    @MainActor
    final class Coordinator {
        var didConfigure = false

        func configureOnce(_ window: NSWindow?) {
            guard !didConfigure, let window else { return }
            didConfigure = true
            window.isOpaque = false
            window.backgroundColor = .clear
            window.titlebarAppearsTransparent = true
            window.titleVisibility = .hidden
            window.styleMask.insert(.fullSizeContentView)
            window.isMovableByWindowBackground = true
            window.hasShadow = true
        }
    }
}

/// Unified transparent frosted-blur window backdrop (zero gradients, light neutral veil).
struct KumoWindowBackdrop: View {
    var configureWindow: Bool = true
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    var body: some View {
        ZStack {
            if reduceTransparency {
                Color(nsColor: .windowBackgroundColor)
            } else {
                KumoWindowBridge(material: .hudWindow, configureWindow: configureWindow)
                (colorScheme == .dark
                    ? Color.black.opacity(0.16)
                    : Color.white.opacity(0.24))
            }
        }
        .ignoresSafeArea()
    }
}

/// Wraps Apple's native `GlassEffectContainer` on macOS 26/27+ so adjacent glass controls fluidly merge.
struct KumoGlassContainer<Content: View>: View {
    let spacing: CGFloat
    @ViewBuilder let content: () -> Content

    init(spacing: CGFloat = 10, @ViewBuilder content: @escaping () -> Content) {
        self.spacing = spacing
        self.content = content
    }

    var body: some View {
        if #available(macOS 26.0, *) {
            GlassEffectContainer(spacing: spacing) {
                content()
            }
        } else {
            content()
        }
    }
}

// MARK: - iOS 27 Clean Rounded Input Field (No Icons Inside Inputs)

/// Clean, icon-free iOS 27 continuous-squircle text/secure field with subtle glass surface and focus ring.
struct KumoInputField: View {
    let placeholder: String
    @Binding var text: String
    var isSecure: Bool = false
    var monospaced: Bool = false
    var centered: Bool = false
    var fontSize: CGFloat = 13
    var onSubmit: (() -> Void)? = nil

    @FocusState private var isFocused: Bool
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 16, style: .continuous)

        Group {
            if isSecure {
                SecureField(placeholder, text: $text)
            } else {
                TextField(placeholder, text: $text)
            }
        }
        .textFieldStyle(.plain)
        .font(
            monospaced
            ? .system(size: fontSize, weight: centered ? .bold : .medium, design: .monospaced)
            : .system(size: fontSize, weight: .medium, design: .rounded)
        )
        .multilineTextAlignment(centered ? .center : .leading)
        .focused($isFocused)
        .onSubmit { onSubmit?() }
        .padding(.horizontal, 15)
        .padding(.vertical, 10)
        .frame(minHeight: 40)
        .background {
            shape
                .fill(
                    colorScheme == .dark
                    ? Color.white.opacity(isFocused ? 0.12 : 0.07)
                    : Color.black.opacity(isFocused ? 0.065 : 0.04)
                )
                .overlay {
                    shape.strokeBorder(
                        isFocused
                        ? KumoPalette.periwinkle.opacity(0.90)
                        : Color.primary.opacity(colorScheme == .dark ? 0.16 : 0.11),
                        lineWidth: isFocused ? 1.4 : 0.85
                    )
                }
        }
        .animation(.spring(response: 0.24, dampingFraction: 0.82), value: isFocused)
    }
}

// MARK: - iOS 27 Full-Capsule Liquid Glass Buttons

enum KumoPillButtonVariant {
    case primary(Color = KumoPalette.violet)
    case secondary
    case compact
}

/// Applies `.glassEffect` directly to the padded label so text and Iconify icons stay razor-sharp.
struct KumoPillButtonStyle: ButtonStyle {
    let variant: KumoPillButtonVariant
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.colorScheme) private var colorScheme

    func makeBody(configuration: Configuration) -> some View {
        let pressed = configuration.isPressed

        styledLabel(configuration.label)
            .contentShape(Capsule())
            .opacity(isEnabled ? (pressed ? 0.88 : 1.0) : 0.45)
            .scaleEffect(pressed ? 0.972 : 1.0)
            .animation(.spring(response: 0.22, dampingFraction: 0.74), value: pressed)
    }

    @ViewBuilder
    private func styledLabel(_ label: Configuration.Label) -> some View {
        switch variant {
        case .primary(let tint):
            let base = label
                .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                .foregroundStyle(.white)
                .padding(.horizontal, 16)
                .frame(minHeight: 40)

            if #available(macOS 26.0, *) {
                base.glassEffect(.regular.tint(tint).interactive(), in: Capsule())
            } else {
                base
                    .background(Capsule().fill(tint))
                    .overlay(Capsule().strokeBorder(Color.white.opacity(0.24), lineWidth: 0.85))
            }

        case .secondary:
            let base = label
                .font(.system(size: 13, weight: .semibold, design: .rounded))
                .foregroundStyle(.primary)
                .padding(.horizontal, 14)
                .frame(minHeight: 38)

            if #available(macOS 26.0, *) {
                base.glassEffect(.regular.interactive(), in: Capsule())
            } else {
                base
                    .background(Capsule().fill(.ultraThinMaterial))
                    .overlay(
                        Capsule().strokeBorder(
                            Color.primary.opacity(colorScheme == .dark ? 0.18 : 0.14),
                            lineWidth: 0.85
                        )
                    )
            }

        case .compact:
            let base = label
                .font(.system(size: 12, weight: .semibold, design: .rounded))
                .foregroundStyle(.primary)
                .padding(.horizontal, 12)
                .frame(minHeight: 30)

            if #available(macOS 26.0, *) {
                base.glassEffect(.regular.interactive(), in: Capsule())
            } else {
                base
                    .background(Capsule().fill(.ultraThinMaterial))
                    .overlay(
                        Capsule().strokeBorder(
                            Color.primary.opacity(colorScheme == .dark ? 0.18 : 0.14),
                            lineWidth: 0.85
                        )
                    )
            }
        }
    }
}

// MARK: - Glass Surface Modifiers

private struct KumoGlassSurfaceModifier: ViewModifier {
    let cornerRadius: CGFloat
    let tint: Color?
    let interactive: Bool
    @Environment(\.colorScheme) private var colorScheme

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        if #available(macOS 26.0, *) {
            content
                .glassEffect(
                    {
                        var g = Glass.regular
                        if let tint { g = g.tint(tint) }
                        if interactive { g = g.interactive() }
                        return g
                    }(),
                    in: shape
                )
        } else {
            content
                .background {
                    shape
                        .fill(
                            colorScheme == .dark
                            ? Color.white.opacity(0.07)
                            : Color.white.opacity(0.55)
                        )
                        .overlay {
                            if let tint {
                                shape.fill(tint.opacity(colorScheme == .dark ? 0.16 : 0.12))
                            }
                        }
                        .overlay {
                            shape.strokeBorder(
                                Color.primary.opacity(colorScheme == .dark ? 0.14 : 0.10),
                                lineWidth: 0.85
                            )
                        }
                }
                .clipShape(shape)
        }
    }
}

private struct KumoGlassCapsuleModifier: ViewModifier {
    let tint: Color?
    let interactive: Bool
    @Environment(\.colorScheme) private var colorScheme

    func body(content: Content) -> some View {
        if #available(macOS 26.0, *) {
            content
                .glassEffect(
                    {
                        var g = Glass.regular
                        if let tint { g = g.tint(tint) }
                        if interactive { g = g.interactive() }
                        return g
                    }(),
                    in: Capsule()
                )
        } else {
            content
                .background {
                    Capsule()
                        .fill(
                            colorScheme == .dark
                            ? Color.white.opacity(0.09)
                            : Color.white.opacity(0.60)
                        )
                        .overlay {
                            if let tint {
                                Capsule().fill(tint.opacity(colorScheme == .dark ? 0.22 : 0.16))
                            }
                        }
                        .overlay {
                            Capsule().strokeBorder(
                                Color.primary.opacity(colorScheme == .dark ? 0.16 : 0.12),
                                lineWidth: 0.85
                            )
                        }
                }
                .clipShape(Capsule())
        }
    }
}

extension View {
    func kumoGlassSurface(
        cornerRadius: CGFloat = 24,
        tint: Color? = nil,
        interactive: Bool = false
    ) -> some View {
        modifier(KumoGlassSurfaceModifier(cornerRadius: cornerRadius, tint: tint, interactive: interactive))
    }

    func kumoGlassCapsule(tint: Color? = nil, interactive: Bool = false) -> some View {
        modifier(KumoGlassCapsuleModifier(tint: tint, interactive: interactive))
    }

    func kumoPrimaryGlassButton(tint: Color = KumoPalette.violet) -> some View {
        buttonStyle(KumoPillButtonStyle(variant: .primary(tint)))
    }

    func kumoSecondaryGlassButton() -> some View {
        buttonStyle(KumoPillButtonStyle(variant: .secondary))
    }

    func kumoCompactGlassButton() -> some View {
        buttonStyle(KumoPillButtonStyle(variant: .compact))
    }
}
