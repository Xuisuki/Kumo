import AppKit
import SwiftUI

struct MenuBarView: View {
    @Bindable var appState: AppState
    @Environment(\.openWindow) private var openWindow

    private var s: KumoStrings { appState.l10n }

    var body: some View {
        ZStack {
            KumoWindowBackdrop(configureWindow: false)

            VStack(alignment: .leading, spacing: 12) {
                heroHeaderCard

                if appState.daemonReachable, let status = appState.status {
                    switch status.phase {
                    case "starting", "connecting", "reconnecting":
                        connectingCard(status)
                    case "unauthenticated":
                        unauthenticatedCard(status)
                    default:
                        bentoMetricsSection(status)

                        if !status.transfers.isEmpty {
                            transfersCard(status.transfers)
                        }

                        actionCluster(status)
                        vaultPillCard(status.encryption)
                    }
                } else {
                    offlineCard
                }

                if let info = appState.infoMessage {
                    feedbackBanner(text: info, icon: .checkCircle, tint: KumoPalette.mint)
                }

                if let error = appState.errorMessage {
                    feedbackBanner(text: error, icon: .warning, tint: KumoPalette.coral)
                }

                floatingFooterBar
            }
            .padding(16)
        }
        .frame(width: 356)
        .animation(.spring(response: 0.34, dampingFraction: 0.82), value: appState.status?.phase)
        .animation(.spring(response: 0.34, dampingFraction: 0.82), value: appState.daemonReachable)
        .onAppear {
            appState.isPopoverOpen = true
            Task { await appState.refresh() }
        }
        .onDisappear {
            appState.isPopoverOpen = false
        }
    }

    // MARK: - Hero Header

    private var heroHeaderCard: some View {
        HStack(spacing: 12) {
            Image(nsImage: NSApp.applicationIconImage)
                .resizable()
                .interpolation(.high)
                .frame(width: 46, height: 46)
                .shadow(color: KumoPalette.violet.opacity(0.36), radius: 10, y: 4)

            VStack(alignment: .leading, spacing: 2) {
                Text("Kumo")
                    .font(.system(size: 17, weight: .bold, design: .rounded))
                Text(headerSubtitle)
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }

            Spacer(minLength: 6)

            statusCapsule
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 12)
        .kumoGlassSurface(cornerRadius: 24)
    }

    private var headerSubtitle: String {
        if let user = appState.status?.user {
            return user.username.isEmpty ? user.name : "@\(user.username)"
        }
        if appState.hasSavedAccount {
            return appState.savedChannelTitle.map { s.cloudChannel($0) } ?? s.accountLinked
        }
        return s.cloudDriveSubtitle
    }

    private var statusColor: Color {
        guard appState.daemonReachable, let status = appState.status else {
            return .secondary
        }
        switch status.phase {
        case "mounted": return status.syncing ? KumoPalette.periwinkle : KumoPalette.mint
        case "connecting", "starting": return KumoPalette.periwinkle
        case "reconnecting", "unauthenticated", "connected": return KumoPalette.amber
        default: return .secondary
        }
    }

    private var statusLabel: String {
        guard appState.daemonReachable, let status = appState.status else {
            return s.statusOffline
        }
        if status.syncing { return s.statusSyncing }
        switch status.phase {
        case "mounted": return s.statusLive
        case "connecting", "starting": return s.statusConnecting
        case "reconnecting": return s.statusRetrying
        case "unauthenticated": return s.statusSetup
        case "connected": return s.statusStandby
        default: return status.mounted ? s.statusLive : s.statusStandby
        }
    }

    private var statusCapsule: some View {
        HStack(spacing: 6) {
            Circle()
                .fill(statusColor)
                .frame(width: 7, height: 7)
                .shadow(color: statusColor.opacity(0.75), radius: 4)
            Text(statusLabel)
                .font(.system(size: 11.5, weight: .semibold, design: .rounded))
                .lineLimit(1)
        }
        .fixedSize(horizontal: true, vertical: false)
        .padding(.horizontal, 11)
        .padding(.vertical, 6)
        .kumoGlassCapsule(tint: statusColor.opacity(0.28))
    }

    // MARK: - Connecting / Reconnecting

    private func connectingCard(_ status: DaemonStatus) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                ProgressView()
                    .controlSize(.small)
                    .tint(KumoPalette.violet)

                VStack(alignment: .leading, spacing: 2) {
                    if status.phase == "reconnecting", let secs = status.retryInSecs {
                        Text(s.reconnectingIn(secs))
                            .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                    } else {
                        Text(s.connectingToTelegram)
                            .font(.system(size: 13.5, weight: .semibold, design: .rounded))
                    }
                    if let proxy = status.proxyUrl {
                        let lower = proxy.lowercased()
                        let kind = (lower.hasPrefix("tg://") || lower.hasPrefix("https://t.me/proxy") || lower.hasPrefix("http://t.me/proxy") || lower.hasPrefix("mtproxy://")) ? "MTProxy" : "SOCKS5"
                        Text(kind)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    } else {
                        Text(s.directMtproto)
                            .font(.system(size: 11.5, weight: .medium, design: .rounded))
                            .foregroundStyle(.secondary)
                    }
                }
            }

            if let err = status.lastError {
                Text(err)
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(11)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .kumoGlassSurface(cornerRadius: 16, tint: KumoPalette.amber.opacity(0.22))
            }

            KumoGlassContainer(spacing: 8) {
                HStack(spacing: 8) {
                    Button {
                        appState.retryConnection()
                    } label: {
                        HStack(spacing: 6) {
                            IconifyIcon(.refresh, size: 15)
                            Text(s.retryNow)
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .kumoPrimaryGlassButton()
                    .disabled(appState.busyAction != nil)

                    Button {
                        appState.selectedSettingsTab = 1
                        openWindow(id: "settings")
                        NSApp.activate(ignoringOtherApps: true)
                    } label: {
                        HStack(spacing: 6) {
                            IconifyIcon(.network, size: 15)
                            Text(s.proxyButton)
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .kumoSecondaryGlassButton()
                }
            }
        }
        .padding(16)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - Unauthenticated

    private func unauthenticatedCard(_ status: DaemonStatus) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(s.signInPrompt)
                .font(.system(size: 12.5, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            KumoGlassContainer(spacing: 8) {
                HStack(spacing: 8) {
                    Button {
                        openWindow(id: "login")
                        NSApp.activate(ignoringOtherApps: true)
                    } label: {
                        HStack(spacing: 7) {
                            IconifyIcon(.qrCode, size: 16)
                            Text(s.signInButton)
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .kumoPrimaryGlassButton()

                    Button {
                        appState.selectedSettingsTab = 1
                        openWindow(id: "settings")
                        NSApp.activate(ignoringOtherApps: true)
                    } label: {
                        HStack(spacing: 6) {
                            IconifyIcon(.network, size: 16)
                            Text(s.proxyButton)
                        }
                    }
                    .kumoSecondaryGlassButton()
                }
            }
        }
        .padding(16)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - Bento Metrics

    private func bentoMetricsSection(_ status: DaemonStatus) -> some View {
        VStack(spacing: 8) {
            KumoGlassContainer(spacing: 8) {
                HStack(spacing: 8) {
                    metricTile(value: "\(status.stats.files)", label: s.filesLabel, icon: .document, tint: KumoPalette.periwinkle)
                    metricTile(value: "\(status.stats.dirs)", label: s.foldersLabel, icon: .folderFiles, tint: KumoPalette.lavender)
                    metricTile(value: appState.formattedStorageSize, label: s.storedLabel, icon: .cloudStorage, tint: KumoPalette.violet)
                }
            }

            if let mp = status.mountPoint {
                HStack(spacing: 8) {
                    IconifyIcon(.drive, size: 15)
                        .foregroundStyle(KumoPalette.periwinkle)
                    Text(mp)
                        .font(.system(size: 11, weight: .medium, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    if let proxy = status.proxyUrl {
                        let lower = proxy.lowercased()
                        let kind = (lower.hasPrefix("tg://") || lower.hasPrefix("https://t.me/proxy") || lower.hasPrefix("http://t.me/proxy") || lower.hasPrefix("mtproxy://")) ? "MTProxy" : "SOCKS5"
                        HStack(spacing: 4) {
                            IconifyIcon(.network, size: 13)
                            Text(kind)
                                .font(.system(size: 10, weight: .semibold, design: .rounded))
                        }
                        .foregroundStyle(KumoPalette.periwinkle)
                    }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .kumoGlassCapsule()
            }
        }
    }

    private func metricTile(value: String, label: String, icon: KumoIcon, tint: Color) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            IconifyIcon(icon, size: 16)
                .foregroundStyle(tint)
            Text(value)
                .font(.system(size: 15, weight: .bold, design: .rounded))
                .monospacedDigit()
                .lineLimit(1)
                .minimumScaleFactor(0.8)
            Text(label)
                .font(.system(size: 11, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 12)
        .padding(.vertical, 11)
        .kumoGlassSurface(cornerRadius: 20)
    }

    // MARK: - Live Transfers

    private func transfersCard(_ transfers: [ActiveTransfer]) -> some View {
        VStack(alignment: .leading, spacing: 9) {
            HStack {
                HStack(spacing: 6) {
                    IconifyIcon(.transfers, size: 15)
                        .foregroundStyle(KumoPalette.periwinkle)
                    Text(s.activeTransfers)
                        .font(.system(size: 12, weight: .semibold, design: .rounded))
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Text("\(transfers.count)")
                    .font(.system(size: 11, weight: .bold, design: .rounded))
                    .monospacedDigit()
                    .foregroundStyle(KumoPalette.periwinkle)
            }

            ForEach(transfers.prefix(3)) { transfer in
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 6) {
                        IconifyIcon(transfer.kind == "upload" ? .cloudUpload : .cloudDownload, size: 15)
                            .foregroundStyle(KumoPalette.periwinkle)
                        Text(transfer.filename)
                            .font(.system(size: 12.5, weight: .semibold, design: .rounded))
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Spacer()
                        Text("\(Int(transfer.progress * 100))%")
                            .font(.system(size: 11.5, weight: .bold, design: .rounded))
                            .monospacedDigit()
                    }
                    ProgressView(value: transfer.progress)
                        .tint(KumoPalette.violet)
                        .controlSize(.small)
                    Text(transfer.formattedBytes)
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(.tertiary)
                }
            }
        }
        .padding(14)
        .kumoGlassSurface(cornerRadius: 22, tint: KumoPalette.violet.opacity(0.14))
    }

    // MARK: - Primary Actions

    private func actionCluster(_ status: DaemonStatus) -> some View {
        KumoGlassContainer(spacing: 8) {
            VStack(spacing: 9) {
                Button {
                    appState.openInFinder()
                } label: {
                    HStack(spacing: 8) {
                        IconifyIcon(.folderOpen, size: 17)
                        Text(s.openInFinder(appState.mountDisplayName))
                    }
                    .frame(maxWidth: .infinity)
                }
                .kumoPrimaryGlassButton()
                .disabled(!status.mounted)

                HStack(spacing: 8) {
                    Button {
                        appState.toggleMount()
                    } label: {
                        HStack(spacing: 6) {
                            IconifyIcon(status.mounted ? .eject : .drive, size: 16)
                            Text(status.mounted ? s.ejectButton : s.mountButton)
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .kumoSecondaryGlassButton()
                    .disabled(appState.busyAction != nil)

                    Button {
                        appState.syncNow()
                    } label: {
                        HStack(spacing: 6) {
                            IconifyIcon(.sync, size: 16)
                            Text(s.syncButton)
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .kumoSecondaryGlassButton()
                    .disabled(status.syncing || appState.busyAction != nil)
                }

                if let busy = appState.busyAction {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.mini)
                        Text(busy)
                            .font(.system(size: 11.5, weight: .medium, design: .rounded))
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    // MARK: - Vault Pill

    private func vaultPillCard(_ enc: EncryptionStatus) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                IconifyIcon(enc.unlocked ? .lockUnlocked : .shieldLocked, size: 20)
                    .foregroundStyle(enc.enabled ? KumoPalette.mint : KumoPalette.periwinkle)

                VStack(alignment: .leading, spacing: 1) {
                    Text(enc.unlocked ? s.vaultUnlocked : (enc.vaultExists ? s.vaultLocked : s.zeroKnowledgeVault))
                        .font(.system(size: 13, weight: .semibold, design: .rounded))
                    Text(enc.enabled ? s.aesActive : s.tapToConfigure)
                        .font(.system(size: 11, weight: .medium, design: .rounded))
                        .foregroundStyle(.secondary)
                }

                Spacer()

                if enc.unlocked {
                    Toggle("", isOn: Binding(
                        get: { enc.enabled },
                        set: { appState.setEncryptionEnabled($0) }
                    ))
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .tint(KumoPalette.violet)
                    .controlSize(.small)
                } else if !enc.vaultExists {
                    Button(s.setUpButton) {
                        appState.selectedSettingsTab = 2
                        openWindow(id: "settings")
                        NSApp.activate(ignoringOtherApps: true)
                    }
                    .kumoCompactGlassButton()
                }
            }

            if enc.vaultExists && !enc.unlocked {
                HStack(spacing: 8) {
                    KumoInputField(
                        placeholder: s.vaultPasswordPlaceholder,
                        text: $appState.unlockPassword,
                        isSecure: true,
                        fontSize: 12.5,
                        onSubmit: { appState.unlockEncryption() }
                    )

                    Button(s.unlockButton) {
                        appState.unlockEncryption()
                    }
                    .kumoPrimaryGlassButton()
                    .disabled(appState.unlockPassword.isEmpty)
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 12)
        .kumoGlassSurface(cornerRadius: 22)
    }

    // MARK: - Offline

    private var offlineCard: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(appState.hasSavedAccount ? s.sleepingPrompt : s.signInPrompt)
                .font(.system(size: 12.5, weight: .medium, design: .rounded))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            KumoGlassContainer(spacing: 8) {
                HStack(spacing: 8) {
                    if appState.hasSavedAccount {
                        Button {
                            appState.startDaemon()
                        } label: {
                            HStack(spacing: 7) {
                                IconifyIcon(.play, size: 17)
                                Text(s.wakeKumo)
                            }
                            .frame(maxWidth: .infinity)
                        }
                        .kumoPrimaryGlassButton()
                        .disabled(appState.busyAction != nil)
                    } else {
                        Button {
                            openWindow(id: "login")
                            NSApp.activate(ignoringOtherApps: true)
                        } label: {
                            HStack(spacing: 7) {
                                IconifyIcon(.qrCode, size: 17)
                                Text(s.signInButton)
                            }
                            .frame(maxWidth: .infinity)
                        }
                        .kumoPrimaryGlassButton()
                    }

                    Button {
                        Task { await appState.refresh() }
                    } label: {
                        IconifyIcon(.refresh, size: 16)
                    }
                    .kumoSecondaryGlassButton()
                    .help(s.refreshHelp)
                }
            }

            if let busy = appState.busyAction {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.mini)
                    Text(busy)
                        .font(.system(size: 11.5, weight: .medium, design: .rounded))
                        .foregroundStyle(.secondary)
                }
            }
        }
        .padding(16)
        .kumoGlassSurface(cornerRadius: 24)
    }

    // MARK: - Banners & Footer

    private func feedbackBanner(text: String, icon: KumoIcon, tint: Color) -> some View {
        HStack(spacing: 9) {
            IconifyIcon(icon, size: 16)
                .foregroundStyle(tint)
            Text(text)
                .font(.system(size: 12, weight: .medium, design: .rounded))
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
        .frame(maxWidth: .infinity, alignment: .leading)
        .kumoGlassSurface(cornerRadius: 18, tint: tint.opacity(0.22))
    }

    private var floatingFooterBar: some View {
        KumoGlassContainer(spacing: 8) {
            HStack(spacing: 8) {
                Button {
                    openWindow(id: "settings")
                    NSApp.activate(ignoringOtherApps: true)
                } label: {
                    HStack(spacing: 5) {
                        IconifyIcon(.settings, size: 14)
                        Text(s.settingsButton)
                    }
                }
                .kumoCompactGlassButton()

                Spacer()

                if appState.daemonReachable {
                    Button {
                        appState.stopDaemon()
                    } label: {
                        HStack(spacing: 5) {
                            IconifyIcon(.sleep, size: 14)
                            Text(s.sleepButton)
                        }
                    }
                    .kumoCompactGlassButton()
                }

                Button {
                    NSApp.terminate(nil)
                } label: {
                    HStack(spacing: 5) {
                        IconifyIcon(.power, size: 14)
                        Text(s.quitButton)
                    }
                }
                .kumoCompactGlassButton()
            }
        }
    }
}
