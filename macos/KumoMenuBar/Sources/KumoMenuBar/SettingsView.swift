import AppKit
import SwiftUI

struct SettingsView: View {
    @Bindable var appState: AppState
    @Environment(\.openWindow) private var openWindow
    @Namespace private var tabNamespace
    @Namespace private var langNamespace
    @State private var showChangePassword = false

    private var s: KumoStrings { appState.l10n }

    private var tabs: [(id: Int, title: String, icon: KumoIcon)] {
        [
            (0, s.tabGeneral, .sparkles),
            (1, s.tabNetwork, .network),
            (2, s.tabVault, .shieldLocked),
            (3, s.tabLogs, .terminal)
        ]
    }

    var body: some View {
        ZStack {
            KumoWindowBackdrop()

            VStack(spacing: 16) {
                floatingTabBar

                Group {
                    switch appState.selectedSettingsTab {
                    case 0: generalTab
                    case 1: networkTab
                    case 2: vaultTab
                    default: logsTab
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
                .transition(.opacity.combined(with: .scale(scale: 0.985)))
            }
            .padding(20)
        }
        .frame(width: 544, height: 492)
        .animation(.spring(response: 0.34, dampingFraction: 0.82), value: appState.selectedSettingsTab)
        .animation(.spring(response: 0.30, dampingFraction: 0.82), value: showChangePassword)
        .animation(.spring(response: 0.28, dampingFraction: 0.82), value: appState.language)
        .onChange(of: appState.selectedSettingsTab) { _, tab in
            if tab == 3 {
                appState.refreshLogs()
            }
        }
    }

    // MARK: - iOS 27 Floating Segmented Tab Bar

    private var floatingTabBar: some View {
        KumoGlassContainer(spacing: 4) {
            HStack(spacing: 4) {
                ForEach(tabs, id: \.id) { tab in
                    let isSelected = appState.selectedSettingsTab == tab.id
                    Button {
                        withAnimation(.spring(response: 0.32, dampingFraction: 0.78)) {
                            appState.selectedSettingsTab = tab.id
                        }
                    } label: {
                        HStack(spacing: 7) {
                            IconifyIcon(tab.icon, size: 15)
                            Text(tab.title)
                                .font(.system(size: 13, weight: .semibold, design: .rounded))
                        }
                        .foregroundStyle(isSelected ? Color.primary : Color.secondary)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 9)
                        .frame(maxWidth: .infinity)
                        .background {
                            if isSelected {
                                Capsule()
                                    .fill(KumoPalette.violet.opacity(0.24))
                                    .matchedGeometryEffect(id: "activeTab", in: tabNamespace)
                            }
                        }
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(5)
            .kumoGlassCapsule()
        }
    }

    // MARK: - General Tab

    private var generalTab: some View {
        ScrollView {
            VStack(spacing: 14) {
                HStack(spacing: 14) {
                    Image(nsImage: NSApp.applicationIconImage)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: 58, height: 58)
                        .shadow(color: KumoPalette.violet.opacity(0.38), radius: 12, y: 4)

                    VStack(alignment: .leading, spacing: 3) {
                        Text("Kumo " + UpdateManager.version)
                            .font(.system(size: 21, weight: .bold, design: .rounded))
                        if let user = appState.status?.user {
                            Text(user.username.isEmpty ? user.name : "\(user.name) · @\(user.username)")
                                .font(.system(size: 13, weight: .medium, design: .rounded))
                                .foregroundStyle(.secondary)
                        } else {
                            Text(appState.status?.phase.capitalized ?? s.standingBy)
                                .font(.system(size: 13, weight: .medium, design: .rounded))
                                .foregroundStyle(.secondary)
                        }
                    }
                    Spacer()
                    Button(s.checkUpdates) { appState.updates.check() }
                        .disabled(!appState.updates.canCheck)
                        .controlSize(.regular)
                }
                .padding(18)
                .kumoGlassSurface(cornerRadius: 24)

                VStack(spacing: 13) {
                    Toggle(s.automaticUpdates, isOn: $appState.updates.automatic)
                        .toggleStyle(.switch)
                        .tint(KumoPalette.violet)
                    Divider().opacity(0.28)
                    // Language selector (RU / EN)
                    HStack(spacing: 12) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(s.languageLabel)
                                .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                            Text(s.languageSubtitle)
                                .font(.system(size: 11.5, weight: .medium, design: .rounded))
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        languageSwitcher
                    }

                    Divider().opacity(0.28)

                    if let ch = appState.status?.channel {
                        glassRow(title: s.storageChannel, value: ch.title)
                    } else if let saved = appState.savedChannelTitle {
                        glassRow(title: s.linkedChannel, value: saved)
                    }
                    if let mp = appState.status?.mountPoint {
                        glassRow(title: s.mountPoint, value: mp, monospaced: true)
                        if appState.status?.mounted == true {
                            Button { appState.openInFinder() } label: {
                                Label(s.finderFavorite, systemImage: "folder")
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            .buttonStyle(.link)
                            .onDrag { NSItemProvider(object: URL(fileURLWithPath: mp) as NSURL) }
                        }
                    }
                    if appState.hasRecoveredFiles {
                        Button(s.recoverFiles) { NSWorkspace.shared.open(appState.recoveryDirectory) }
                    }

                    if appState.status?.channel != nil || appState.savedChannelTitle != nil {
                        Divider().opacity(0.28)
                    }

                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(s.launchAtLogin)
                                .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                            Text(s.launchAtLoginSubtitle)
                                .font(.system(size: 11.5, weight: .medium, design: .rounded))
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Toggle("", isOn: Binding(
                            get: { appState.launchAgentInstalled },
                            set: { appState.setLaunchAtLogin($0) }
                        ))
                        .labelsHidden()
                        .toggleStyle(.switch)
                        .tint(KumoPalette.violet)
                        .disabled(appState.busyAction != nil)
                    }

                    if appState.status?.user == nil {
                        Divider().opacity(0.28)
                        Button {
                            openWindow(id: "login")
                            NSApp.activate(ignoringOtherApps: true)
                        } label: {
                            HStack(spacing: 8) {
                                IconifyIcon(.qrCode, size: 17)
                                Text(s.signInOrSwitch)
                            }
                            .frame(maxWidth: .infinity)
                        }
                        .kumoPrimaryGlassButton()
                    }
                }
                .padding(18)
                .kumoGlassSurface(cornerRadius: 24)
            }
        }
    }

    private var languageSwitcher: some View {
        HStack(spacing: 3) {
            ForEach(AppLanguage.allCases) { lang in
                let selected = appState.language == lang
                Button {
                    withAnimation(.spring(response: 0.28, dampingFraction: 0.8)) {
                        appState.language = lang
                    }
                } label: {
                    Text(lang.nativeTitle)
                        .font(.system(size: 12, weight: .semibold, design: .rounded))
                        .foregroundStyle(selected ? Color.primary : Color.secondary)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background {
                            if selected {
                                Capsule()
                                    .fill(KumoPalette.violet.opacity(0.26))
                                    .matchedGeometryEffect(id: "langPill", in: langNamespace)
                            }
                        }
                }
                .buttonStyle(.plain)
            }
        }
        .padding(3)
        .kumoGlassCapsule()
    }

    // MARK: - Network Tab

    private var networkTab: some View {
        ScrollView {
            VStack(spacing: 14) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        HStack(spacing: 10) {
                            IconifyIcon(.network, size: 20)
                                .foregroundStyle(KumoPalette.periwinkle)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(s.connectionStatus)
                                    .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                                Text(appState.status?.phase.capitalized ?? s.daemonSleeping)
                                    .font(.system(size: 12, weight: .medium, design: .rounded))
                                    .foregroundStyle(.secondary)
                            }
                        }
                        Spacer()
                        if appState.daemonReachable {
                            Button {
                                appState.retryConnection()
                            } label: {
                                HStack(spacing: 5) {
                                    IconifyIcon(.refresh, size: 14)
                                    Text(s.retryNow)
                                }
                            }
                            .kumoCompactGlassButton()
                            .disabled(appState.busyAction != nil)
                        }
                    }

                    if let err = appState.status?.lastError {
                        Text(err)
                            .font(.system(size: 12, weight: .medium, design: .rounded))
                            .foregroundStyle(KumoPalette.amber)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .padding(18)
                .kumoGlassSurface(cornerRadius: 24)

                VStack(alignment: .leading, spacing: 12) {
                    Text(s.socks5Title)
                        .font(.system(size: 13.5, weight: .semibold, design: .rounded))

                    HStack(spacing: 8) {
                        KumoInputField(
                            placeholder: "tg://proxy?server=... / socks5://127.0.0.1:1080",
                            text: $appState.proxyInput,
                            isSecure: true,
                            monospaced: true,
                            onSubmit: { appState.saveProxy() }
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

                    Text(s.socks5Help)
                        .font(.system(size: 11.5, weight: .medium, design: .rounded))
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)

                    KumoGlassContainer(spacing: 8) {
                        HStack(spacing: 8) {
                            Button {
                                appState.saveProxy()
                            } label: {
                                HStack(spacing: 7) {
                                    IconifyIcon(.save, size: 15)
                                    Text(s.saveAndReconnect)
                                }
                            }
                            .kumoPrimaryGlassButton()
                            .disabled(appState.busyAction != nil)

                            Button {
                                appState.clearProxy()
                            } label: {
                                Text(s.directConnection)
                            }
                            .kumoSecondaryGlassButton()
                            .disabled(appState.busyAction != nil || (appState.proxyInput.isEmpty && appState.status?.proxyUrl == nil))
                        }
                    }
                }
                .padding(18)
                .kumoGlassSurface(cornerRadius: 24)

                statusMessages
            }
        }
    }

    // MARK: - Vault Tab

    private var vaultTab: some View {
        ScrollView {
            VStack(spacing: 14) {
                VStack(alignment: .leading, spacing: 13) {
                    HStack(spacing: 8) {
                        IconifyIcon(.shieldLocked, size: 20)
                            .foregroundStyle(KumoPalette.periwinkle)
                        Text(s.vaultCardTitle)
                            .font(.system(size: 14, weight: .bold, design: .rounded))
                        Spacer()
                    }

                    if let enc = appState.status?.encryption, appState.status?.connected == true {
                        glassRow(title: s.cloudVault, value: enc.vaultExists ? s.presentText : s.notCreatedText)
                        glassRow(title: s.keychainLabel, value: enc.unlocked ? s.unlockedText : s.lockedText)

                        if enc.unlocked {
                            Divider().opacity(0.28)
                            HStack {
                                Text(s.encryptNewUploads)
                                    .font(.system(size: 13, weight: .semibold, design: .rounded))
                                Spacer()
                                Toggle("", isOn: Binding(
                                    get: { enc.enabled },
                                    set: { appState.setEncryptionEnabled($0) }
                                ))
                                .labelsHidden()
                                .toggleStyle(.switch)
                                .tint(KumoPalette.violet)
                                .disabled(appState.busyAction != nil)
                            }
                        }

                        if !enc.vaultExists {
                            Divider().opacity(0.28)
                            KumoInputField(
                                placeholder: s.createMasterPwPlaceholder,
                                text: $appState.newVaultPassword,
                                isSecure: true
                            )
                            KumoInputField(
                                placeholder: s.confirmMasterPwPlaceholder,
                                text: $appState.confirmVaultPassword,
                                isSecure: true,
                                onSubmit: { appState.createOrEnableEncryption() }
                            )
                            Button {
                                appState.createOrEnableEncryption()
                            } label: {
                                HStack(spacing: 7) {
                                    IconifyIcon(.shieldLocked, size: 16)
                                    Text(s.createVaultButton)
                                }
                                .frame(maxWidth: .infinity)
                            }
                            .kumoPrimaryGlassButton()
                            .disabled(appState.busyAction != nil || appState.newVaultPassword.count < 6)
                        } else if !enc.unlocked {
                            Divider().opacity(0.28)
                            HStack(spacing: 8) {
                                KumoInputField(
                                    placeholder: s.masterVaultPwPlaceholder,
                                    text: $appState.unlockPassword,
                                    isSecure: true,
                                    onSubmit: { appState.unlockEncryption() }
                                )
                                Button(s.unlockButton) { appState.unlockEncryption() }
                                    .kumoPrimaryGlassButton()
                                    .disabled(appState.unlockPassword.isEmpty || appState.busyAction != nil)
                            }
                        } else {
                            Divider().opacity(0.28)
                            Button {
                                showChangePassword.toggle()
                            } label: {
                                HStack(spacing: 7) {
                                    IconifyIcon(.key, size: 15)
                                        .foregroundStyle(KumoPalette.periwinkle)
                                    Text(showChangePassword ? s.hideMasterPw : s.changeMasterPw)
                                        .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                                    Spacer()
                                }
                            }
                            .buttonStyle(.plain)

                            if showChangePassword {
                                VStack(spacing: 10) {
                                    KumoInputField(
                                        placeholder: s.currentPwPlaceholder,
                                        text: $appState.currentVaultPassword,
                                        isSecure: true
                                    )
                                    KumoInputField(
                                        placeholder: s.newPwPlaceholder,
                                        text: $appState.newVaultPassword,
                                        isSecure: true
                                    )
                                    KumoInputField(
                                        placeholder: s.confirmNewPwPlaceholder,
                                        text: $appState.confirmVaultPassword,
                                        isSecure: true,
                                        onSubmit: { appState.changeEncryptionPassword() }
                                    )
                                    Button {
                                        appState.changeEncryptionPassword()
                                    } label: {
                                        Text(s.updatePwButton)
                                            .frame(maxWidth: .infinity)
                                    }
                                    .kumoPrimaryGlassButton()
                                    .disabled(appState.busyAction != nil || appState.currentVaultPassword.isEmpty || appState.newVaultPassword.count < 6)
                                }
                                .transition(.opacity.combined(with: .move(edge: .top)))
                            }
                        }
                    } else {
                        Text(s.connectForVault)
                            .font(.system(size: 12, weight: .medium, design: .rounded))
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .padding(18)
                .kumoGlassSurface(cornerRadius: 24)

                statusMessages
            }
        }
    }

    // MARK: - Cache & Logs Tab

    private var logsTab: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                IconifyIcon(.cloudStorage, size: 22)
                    .foregroundStyle(KumoPalette.periwinkle)
                VStack(alignment: .leading, spacing: 2) {
                    Text(s.diskReadCache(appState.formattedCacheSize))
                        .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                    Text(s.cacheSubtitle)
                        .font(.system(size: 11.5, weight: .medium, design: .rounded))
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button {
                    appState.clearCache()
                } label: {
                    HStack(spacing: 5) {
                        IconifyIcon(.trash, size: 14)
                        Text(s.clearButton)
                    }
                }
                .kumoCompactGlassButton()
                .disabled(!appState.daemonReachable || appState.busyAction != nil)
            }
            .padding(16)
            .kumoGlassSurface(cornerRadius: 22)

            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    HStack(spacing: 6) {
                        IconifyIcon(.terminal, size: 16)
                            .foregroundStyle(KumoPalette.periwinkle)
                        Text(s.daemonLogTitle)
                            .font(.system(size: 13, weight: .semibold, design: .rounded))
                    }
                    Spacer()
                    KumoGlassContainer(spacing: 6) {
                        HStack(spacing: 6) {
                            Button {
                                appState.refreshLogs()
                            } label: {
                                HStack(spacing: 4) {
                                    IconifyIcon(.refresh, size: 13)
                                    Text(s.refreshButton)
                                }
                            }
                            .kumoCompactGlassButton()

                            Button {
                                appState.revealLogInFinder()
                            } label: {
                                HStack(spacing: 4) {
                                    IconifyIcon(.folderOpen, size: 13)
                                    Text(s.revealButton)
                                }
                            }
                            .kumoCompactGlassButton()
                        }
                    }
                }

                ScrollView {
                    Text(appState.logLines.isEmpty ? s.noLogOutput : appState.logLines.joined(separator: "\n"))
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(12)
                }
                .frame(maxHeight: .infinity)
                .background(.black.opacity(0.14), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            }
            .padding(16)
            .kumoGlassSurface(cornerRadius: 24)
        }
        .onAppear {
            appState.refreshLogs()
        }
    }

    // MARK: - Helpers

    private func glassRow(title: String, value: String, monospaced: Bool = false) -> some View {
        HStack {
            Text(title)
                .font(.system(size: 12.5, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
            Spacer()
            Text(value)
                .font(monospaced ? .system(size: 11.5, design: .monospaced) : .system(size: 12.5, weight: .semibold, design: .rounded))
                .lineLimit(1)
                .truncationMode(.middle)
        }
    }

    @ViewBuilder
    private var statusMessages: some View {
        if let info = appState.infoMessage {
            HStack(spacing: 8) {
                IconifyIcon(.checkCircle, size: 16).foregroundStyle(KumoPalette.mint)
                Text(info)
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 9)
            .frame(maxWidth: .infinity, alignment: .leading)
            .kumoGlassSurface(cornerRadius: 16, tint: KumoPalette.mint.opacity(0.20))
        }
        if let err = appState.errorMessage {
            HStack(spacing: 8) {
                IconifyIcon(.warning, size: 16).foregroundStyle(KumoPalette.coral)
                Text(err)
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 9)
            .frame(maxWidth: .infinity, alignment: .leading)
            .kumoGlassSurface(cornerRadius: 16, tint: KumoPalette.coral.opacity(0.20))
        }
    }
}
