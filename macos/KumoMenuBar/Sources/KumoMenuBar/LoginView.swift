import AppKit
import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI

struct LoginView: View {
    @Bindable var appState: AppState
    @Environment(\.dismiss) private var dismiss
    @Namespace private var modeNamespace
    @State private var showProxyField = false

    private var s: KumoStrings { appState.l10n }

    private var qr: QrState {
        appState.status?.qr ?? .empty
    }

    private var needsCredentials: Bool {
        appState.showApiKeyEditor || !(appState.status?.apiConfigured ?? false)
    }

    var body: some View {
        ZStack {
            KumoWindowBackdrop()

            VStack(spacing: 16) {
                header

                if qr.stage == "done" {
                    successCard
                } else if qr.needsPassword || qr.stage == "password" {
                    twoFactorCard
                } else if qr.stage == "phone_code" {
                    phoneCodeCard
                } else {
                    modeSwitcher

                    if needsCredentials && !qr.active {
                        credentialsCard
                    }

                    if appState.authMethod == 0 {
                        qrSection
                    } else {
                        phoneSection
                    }
                }

                if let err = appState.authError ?? qr.error {
                    HStack(spacing: 9) {
                        IconifyIcon(.warning, size: 17)
                            .foregroundStyle(KumoPalette.coral)
                        Text(err)
                            .font(.system(size: 12, weight: .medium, design: .rounded))
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .kumoGlassSurface(cornerRadius: 18, tint: KumoPalette.coral.opacity(0.22))
                }
            }
            .padding(22)
        }
        .frame(width: 420)
        .fixedSize(horizontal: false, vertical: true)
        .animation(.spring(response: 0.34, dampingFraction: 0.82), value: qr.stage)
        .animation(.spring(response: 0.34, dampingFraction: 0.82), value: appState.authMethod)
        .animation(.spring(response: 0.34, dampingFraction: 0.82), value: qr.url)
        .animation(.spring(response: 0.30, dampingFraction: 0.82), value: showProxyField)
        .onAppear {
            appState.isLoginWindowOpen = true
            appState.authError = nil
            Task {
                await appState.refresh()
                if appState.status?.apiConfigured == true && appState.authMethod == 0 && qr.stage != "qr" && qr.stage != "connecting" {
                    appState.startQrAuth()
                }
            }
        }
        .onDisappear {
            appState.isLoginWindowOpen = false
            if qr.active && qr.stage != "done" {
                appState.cancelAuth()
            }
        }
        .onChange(of: qr.stage) { _, stage in
            if stage == "done" {
                Task {
                    try? await Task.sleep(for: .milliseconds(1100))
                    dismiss()
                }
            }
        }
    }

    // MARK: - Header

    private var header: some View {
        VStack(spacing: 8) {
            Image(nsImage: NSApp.applicationIconImage)
                .resizable()
                .interpolation(.high)
                .frame(width: 62, height: 62)
                .shadow(color: KumoPalette.violet.opacity(0.42), radius: 14, y: 5)

            Text(s.signInTitle)
                .font(.system(size: 20, weight: .bold, design: .rounded))

            Text(s.signInSubtitle)
                .font(.system(size: 12, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: - Mode Switcher

    private var modeSwitcher: some View {
        KumoGlassContainer(spacing: 4) {
            HStack(spacing: 4) {
                modeTab(id: 0, title: s.tabQrCode, icon: .qrCode)
                modeTab(id: 1, title: s.tabPhone, icon: .smartphone)
            }
            .padding(5)
            .kumoGlassCapsule()
        }
    }

    private func modeTab(id: Int, title: String, icon: KumoIcon) -> some View {
        let selected = appState.authMethod == id
        return Button {
            if appState.authMethod != id {
                appState.cancelAuth()
                withAnimation(.spring(response: 0.32, dampingFraction: 0.8)) {
                    appState.authMethod = id
                }
            }
        } label: {
            HStack(spacing: 7) {
                IconifyIcon(icon, size: 15)
                Text(title)
                    .font(.system(size: 13, weight: .semibold, design: .rounded))
            }
            .foregroundStyle(selected ? Color.primary : Color.secondary)
            .padding(.vertical, 8)
            .frame(maxWidth: .infinity)
            .background {
                if selected {
                    Capsule()
                        .fill(KumoPalette.violet.opacity(0.24))
                        .matchedGeometryEffect(id: "loginMode", in: modeNamespace)
                }
            }
        }
        .buttonStyle(.plain)
    }

    // MARK: - API Credentials (one-time, icon-free inputs)

    private var credentialsCard: some View {
        VStack(alignment: .leading, spacing: 11) {
            HStack {
                HStack(spacing: 6) {
                    IconifyIcon(.key, size: 15)
                        .foregroundStyle(KumoPalette.periwinkle)
                    Text(s.telegramApiKeys)
                        .font(.system(size: 13, weight: .semibold, design: .rounded))
                }
                Spacer()
                Button {
                    if let url = URL(string: "https://my.telegram.org") {
                        NSWorkspace.shared.open(url)
                    }
                } label: {
                    HStack(spacing: 4) {
                        Text("my.telegram.org")
                            .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                        IconifyIcon(.externalLink, size: 13)
                    }
                }
                .buttonStyle(.plain)
                .foregroundStyle(KumoPalette.periwinkle)
            }

            KumoInputField(
                placeholder: s.apiIdPlaceholder,
                text: $appState.authApiId,
                monospaced: true
            )

            KumoInputField(
                placeholder: s.apiHashPlaceholder,
                text: $appState.authApiHash,
                isSecure: true,
                monospaced: true
            )

            Button {
                showProxyField.toggle()
            } label: {
                HStack(spacing: 6) {
                    IconifyIcon(.network, size: 14)
                        .foregroundStyle(KumoPalette.periwinkle)
                    Text(showProxyField ? s.hideProxyOptional : s.addProxyOptional)
                        .font(.system(size: 12, weight: .medium, design: .rounded))
                        .foregroundStyle(.secondary)
                    Spacer()
                }
                .padding(.top, 2)
            }
            .buttonStyle(.plain)

            if showProxyField {
                HStack(spacing: 8) {
                    KumoInputField(
                        placeholder: "tg://proxy?server=... / socks5://127.0.0.1:1080",
                        text: $appState.proxyInput,
                        isSecure: true,
                        monospaced: true,
                        fontSize: 12.5
                    )
                    Button {
                        if let clip = NSPasteboard.general.string(forType: .string)?
                            .trimmingCharacters(in: .whitespacesAndNewlines),
                           !clip.isEmpty {
                            appState.proxyInput = clip
                        }
                    } label: {
                        Text(s.pasteButton)
                    }
                    .kumoCompactGlassButton()
                }
                .transition(.opacity.combined(with: .move(edge: .top)))
            }
        }
        .padding(16)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - QR Section

    private var qrSection: some View {
        VStack(spacing: 14) {
            if let url = qr.url, let img = makeQrImage(from: url) {
                Image(nsImage: img)
                    .interpolation(.none)
                    .resizable()
                    .frame(width: 206, height: 206)
                    .padding(16)
                    .background(Color.white, in: RoundedRectangle(cornerRadius: 24, style: .continuous))
                    .shadow(color: KumoPalette.violet.opacity(0.28), radius: 18, y: 6)

                Text(s.qrInstructions)
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)

                Button {
                    appState.cancelAuth()
                } label: {
                    Text(s.cancelButton)
                        .frame(maxWidth: .infinity)
                }
                .kumoSecondaryGlassButton()
            } else if qr.stage == "connecting" || appState.authBusy {
                VStack(spacing: 12) {
                    ProgressView()
                        .tint(KumoPalette.violet)
                    Text(s.generatingQr)
                        .font(.system(size: 13, weight: .semibold, design: .rounded))
                        .foregroundStyle(.secondary)
                    Button(s.cancelButton) {
                        appState.cancelAuth()
                    }
                    .kumoCompactGlassButton()
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 26)
            } else {
                VStack(spacing: 10) {
                    Button {
                        appState.startQrAuth()
                    } label: {
                        HStack(spacing: 8) {
                            IconifyIcon(.qrCode, size: 17)
                            Text(s.generateQrButton)
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .kumoPrimaryGlassButton()
                    .disabled(appState.authBusy)

                    if appState.status?.apiConfigured == true && !appState.showApiKeyEditor {
                        Button(s.changeKeysOrProxy) {
                            appState.showApiKeyEditor = true
                        }
                        .font(.system(size: 12, weight: .medium, design: .rounded))
                        .buttonStyle(.plain)
                        .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - Phone Section

    private var phoneSection: some View {
        VStack(spacing: 12) {
            KumoInputField(
                placeholder: "+7 999 123 45 67",
                text: $appState.authPhone,
                monospaced: true,
                onSubmit: { appState.requestPhoneAuth() }
            )

            Button {
                appState.requestPhoneAuth()
            } label: {
                if appState.authBusy {
                    ProgressView()
                        .controlSize(.small)
                        .tint(.white)
                        .frame(maxWidth: .infinity)
                } else {
                    HStack(spacing: 8) {
                        IconifyIcon(.send, size: 16)
                        Text(s.sendCodeButton)
                    }
                    .frame(maxWidth: .infinity)
                }
            }
            .kumoPrimaryGlassButton()
            .disabled(appState.authBusy || appState.authPhone.trimmingCharacters(in: .whitespaces).isEmpty)

            if appState.status?.apiConfigured == true && !appState.showApiKeyEditor {
                Button(s.changeKeysOrProxy) {
                    appState.showApiKeyEditor = true
                }
                .font(.system(size: 12, weight: .medium, design: .rounded))
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
            }
        }
        .padding(16)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - Phone Code Verification

    private var phoneCodeCard: some View {
        VStack(spacing: 14) {
            IconifyIcon(.smartphone, size: 30)
                .foregroundStyle(KumoPalette.periwinkle)

            Text(s.enterCodeTitle)
                .font(.system(size: 16, weight: .bold, design: .rounded))

            Text(s.enterCodeSubtitle)
                .font(.system(size: 12, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)

            KumoInputField(
                placeholder: "12345",
                text: $appState.authCode,
                monospaced: true,
                centered: true,
                fontSize: 19,
                onSubmit: { appState.verifyPhoneAuth() }
            )

            KumoGlassContainer(spacing: 8) {
                HStack(spacing: 8) {
                    Button(s.backButton) {
                        appState.cancelAuth()
                    }
                    .kumoSecondaryGlassButton()

                    Button {
                        appState.verifyPhoneAuth()
                    } label: {
                        Text(s.verifyCodeButton)
                            .frame(maxWidth: .infinity)
                    }
                    .kumoPrimaryGlassButton()
                    .disabled(appState.authBusy || appState.authCode.isEmpty)
                }
            }
        }
        .padding(18)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - 2FA Cloud Password

    private var twoFactorCard: some View {
        VStack(spacing: 14) {
            IconifyIcon(.shieldLocked, size: 32)
                .foregroundStyle(KumoPalette.periwinkle)

            Text(s.twoFactorTitle)
                .font(.system(size: 16, weight: .bold, design: .rounded))

            if let hint = qr.passwordHint, !hint.isEmpty {
                Text(s.passwordHint(hint))
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
            } else {
                Text(s.twoFactorSubtitle)
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
            }

            KumoInputField(
                placeholder: s.twoFactorPlaceholder,
                text: $appState.authTwoFactorPassword,
                isSecure: true,
                onSubmit: { appState.submitTwoFactorAuth() }
            )

            KumoGlassContainer(spacing: 8) {
                HStack(spacing: 8) {
                    Button(s.cancelButton) {
                        appState.cancelAuth()
                    }
                    .kumoSecondaryGlassButton()

                    Button {
                        appState.submitTwoFactorAuth()
                    } label: {
                        Text(s.unlockAccountButton)
                            .frame(maxWidth: .infinity)
                    }
                    .kumoPrimaryGlassButton()
                    .disabled(appState.authBusy || appState.authTwoFactorPassword.isEmpty)
                }
            }
        }
        .padding(18)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - Success

    private var successCard: some View {
        VStack(spacing: 10) {
            IconifyIcon(.checkCircle, size: 42)
                .foregroundStyle(KumoPalette.mint)
            Text(s.signedInTitle)
                .font(.system(size: 17, weight: .bold, design: .rounded))
            Text(s.mountingDriveSubtitle)
                .font(.system(size: 12, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 26)
        .kumoGlassSurface(cornerRadius: 24, tint: KumoPalette.mint.opacity(0.18))
    }

    // MARK: - QR Renderer

    private func makeQrImage(from string: String) -> NSImage? {
        let context = CIContext()
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(string.utf8)
        filter.correctionLevel = "M"
        guard let output = filter.outputImage else { return nil }
        let scaled = output.transformed(by: CGAffineTransform(scaleX: 10, y: 10))
        guard let cgImage = context.createCGImage(scaled, from: scaled.extent) else { return nil }
        return NSImage(cgImage: cgImage, size: NSSize(width: 206, height: 206))
    }
}
