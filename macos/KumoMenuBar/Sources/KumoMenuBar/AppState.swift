import AppKit
import Foundation
import Observation

@MainActor
@Observable
final class AppState {
    var updates = UpdateManager()
    var hasRecoveredFiles = false
    var recoveryDirectory: URL {
        URL(fileURLWithPath: client.socketPath).deletingLastPathComponent().appendingPathComponent("Recovered")
    }

    var language: AppLanguage = AppLanguage.loadSaved() {
        didSet { language.persist() }
    }

    var l10n: KumoStrings {
        KumoStrings(language: language)
    }

    var status: DaemonStatus?
    var daemonReachable = false
    var hasSavedAccount = false
    var savedChannelTitle: String?
    var busyAction: String?
    var errorMessage: String?
    var infoMessage: String?

    // Encryption vault fields
    var unlockPassword = ""
    var newVaultPassword = ""
    var confirmVaultPassword = ""
    var currentVaultPassword = ""

    // In-app auth fields (no Terminal needed)
    var authMethod = 0 // 0 = QR Code, 1 = Phone
    var authApiId = ""
    var authApiHash = ""
    var authPhone = ""
    var authCode = ""
    var authTwoFactorPassword = ""
    var authBusy = false
    var authError: String?
    var showApiKeyEditor = false

    // Network & logs
    var proxyInput = ""
    var logLines: [String] = []
    var launchAgentInstalled = false
    var selectedSettingsTab = 0

    private let client = DaemonClient()
    private var pollTask: Task<Void, Never>?
    private var userStoppedDaemon = false
    private var autoStartAttempted = false
    private var styledMountPoint: String?
    private var proxyInitialized = false
    var isPopoverOpen = false
    var isLoginWindowOpen = false

    var menuBarIconState: MenuBarIcon.State {
        guard daemonReachable, let status else { return .offline }
        if status.phase == "connecting" || status.phase == "reconnecting" || status.phase == "starting" {
            return .reconnecting
        }
        if status.syncing || !status.transfers.isEmpty { return .syncing }
        return status.mounted ? .mounted : .standby
    }

    var formattedStorageSize: String {
        let bytes = Int64(status?.stats.bytes ?? 0)
        return ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
    }

    var formattedCacheSize: String {
        let bytes = Int64(status?.cacheBytes ?? 0)
        return ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
    }

    var isApiConfigured: Bool {
        status?.apiConfigured == true || !authApiId.isEmpty
    }

    var cliBinaryURL: URL? {
        let bundled = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/kumod")
        if FileManager.default.isExecutableFile(atPath: bundled.path) {
            return bundled
        }
        if let exeDir = Bundle.main.executableURL?.deletingLastPathComponent() {
            let sibling = exeDir.appendingPathComponent("kumod")
            if FileManager.default.isExecutableFile(atPath: sibling.path) {
                return sibling
            }
        }
        for path in ["/usr/local/bin/kumo", "/opt/homebrew/bin/kumo"]
        where FileManager.default.isExecutableFile(atPath: path) {
            return URL(fileURLWithPath: path)
        }
        return nil
    }

    var daemonLogURL: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Logs/Kumo/daemon.log")
    }

    func refreshConfigState() {
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent("Library/Application Support")
        let cfgPath = appSupport.appendingPathComponent("Kumo/config.json").path
        guard let data = FileManager.default.contents(atPath: cfgPath),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            hasSavedAccount = false
            savedChannelTitle = nil
            return
        }

        hasRecoveredFiles = (try? FileManager.default.contentsOfDirectory(atPath: recoveryDirectory.path).isEmpty) == false
        if authApiId.isEmpty, let idNum = obj["api_id"] as? Int {
            authApiId = String(idNum)
        }

        guard let ch = obj["channel"] as? [String: Any] else {
            hasSavedAccount = obj["api_id"] != nil
            savedChannelTitle = nil
            return
        }
        let wasSaved = hasSavedAccount
        hasSavedAccount = true
        savedChannelTitle = ch["title"] as? String ?? "Kumo"
        if !wasSaved {
            autoStartAttempted = false
            userStoppedDaemon = false
        }
    }

    func startPolling() {
        refreshLaunchAgentState()
        refreshConfigState()
        guard pollTask == nil else { return }
        pollTask = Task {
            while !Task.isCancelled {
                await refresh()
                // Always auto-start the lightweight daemon on launch so in-app QR auth & status work immediately
                if !daemonReachable && !userStoppedDaemon && !autoStartAttempted && busyAction == nil {
                    autoStartAttempted = true
                    startDaemon()
                }
                let activeTransfer = status?.syncing == true || !(status?.transfers.isEmpty ?? true)
                let activeAuth = isLoginWindowOpen || status?.qr.active == true
                if activeAuth {
                    try? await Task.sleep(for: .milliseconds(750), tolerance: .milliseconds(150))
                } else if isPopoverOpen || activeTransfer || busyAction != nil {
                    try? await Task.sleep(for: .milliseconds(1300), tolerance: .milliseconds(250))
                } else {
                    try? await Task.sleep(for: .seconds(20), tolerance: .seconds(5))
                }
            }
        }
    }

    func refreshLaunchAgentState() {
        let plist = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/LaunchAgents/com.kumo.daemon.plist")
        launchAgentInstalled = FileManager.default.fileExists(atPath: plist.path)
    }

    var mountDisplayName: String {
        if let mp = status?.mountPoint {
            let name = (mp as NSString).lastPathComponent
            if !name.isEmpty { return name }
        }
        if let u = status?.user?.username, !u.isEmpty {
            return "@\(u)"
        }
        return "Kumo"
    }

    func refresh() async {
        refreshConfigState()
        do {
            let latest = try await client.fetchStatus()
            status = latest
            daemonReachable = true
            userStoppedDaemon = false
            if !proxyInitialized {
                if proxyInput.isEmpty { proxyInput = latest.proxyUrl ?? "" }
                proxyInitialized = true
            }
            if latest.mounted, let mp = latest.mountPoint, styledMountPoint != mp {
                styledMountPoint = mp
                NSWorkspace.shared.setIcon(NSApp.applicationIconImage, forFile: mp, options: [])
            } else if !latest.mounted {
                styledMountPoint = nil
            }
            if busyAction == nil {
                errorMessage = nil
            }
        } catch {
            daemonReachable = false
            status = nil
        }
    }

    private func ensureDaemonReady() async throws {
        if (try? await client.fetchStatus()) != nil {
            daemonReachable = true
            return
        }
        guard let bin = cliBinaryURL else {
            throw NSError(domain: "Kumo", code: -1, userInfo: [NSLocalizedDescriptionKey: "Bundled kumod binary not found."])
        }
        let logURL = daemonLogURL
        try? FileManager.default.createDirectory(
            at: logURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        FileManager.default.createFile(atPath: logURL.path, contents: nil)
        let logHandle = try FileHandle(forWritingTo: logURL)

        let proc = Process()
        proc.executableURL = bin
        proc.arguments = ["daemon", "run"]
        proc.standardOutput = logHandle
        proc.standardError = logHandle
        try proc.run()

        for _ in 0..<25 {
            try? await Task.sleep(for: .milliseconds(200))
            if (try? await client.fetchStatus()) != nil {
                daemonReachable = true
                return
            }
            if !proc.isRunning {
                let tail = Self.readLogTail(url: logURL)
                let msg = tail.isEmpty ? "Daemon exited with code \(proc.terminationStatus)." : tail
                throw NSError(domain: "Kumo", code: Int(proc.terminationStatus), userInfo: [NSLocalizedDescriptionKey: msg])
            }
        }
        throw NSError(domain: "Kumo", code: -1, userInfo: [NSLocalizedDescriptionKey: "Timed out waiting for Kumo daemon."])
    }

    func startDaemon() {
        userStoppedDaemon = false
        runAction(label: l10n.busyStarting) {
            try await self.ensureDaemonReady()
        }
    }

    private static func readLogTail(url: URL) -> String {
        guard let text = try? String(contentsOf: url, encoding: .utf8) else { return "" }
        let lines = text.split(separator: "\n", omittingEmptySubsequences: true)
        return lines.suffix(3).joined(separator: " | ")
    }

    // MARK: - Native In-App Auth (QR + Phone + 2FA)

    private func parsedCredentials() -> (Int?, String?, String?) {
        let trimmedId = authApiId.trimmingCharacters(in: .whitespacesAndNewlines)
        let apiId = Int(trimmedId)
        let trimmedHash = authApiHash.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let apiHash = trimmedHash.isEmpty ? nil : trimmedHash
        let trimmedProxy = proxyInput.trimmingCharacters(in: .whitespacesAndNewlines)
        let proxy = trimmedProxy.isEmpty ? nil : trimmedProxy
        return (apiId, apiHash, proxy)
    }

    func startQrAuth() {
        guard !authBusy else { return }
        authBusy = true
        authError = nil
        Task {
            do {
                try await ensureDaemonReady()
                let (apiId, apiHash, proxy) = parsedCredentials()
                try await client.startQrLogin(apiId: apiId, apiHash: apiHash, proxyUrl: proxy)
                showApiKeyEditor = false
                await refresh()
            } catch {
                authError = error.localizedDescription
            }
            authBusy = false
        }
    }

    func requestPhoneAuth() {
        guard !authBusy else { return }
        let phone = authPhone.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !phone.isEmpty else {
            authError = l10n.errEnterPhone
            return
        }
        authBusy = true
        authError = nil
        Task {
            do {
                try await ensureDaemonReady()
                let (apiId, apiHash, proxy) = parsedCredentials()
                try await client.requestPhoneCode(apiId: apiId, apiHash: apiHash, phone: phone, proxyUrl: proxy)
                showApiKeyEditor = false
                await refresh()
            } catch {
                authError = error.localizedDescription
            }
            authBusy = false
        }
    }

    func verifyPhoneAuth() {
        guard !authBusy else { return }
        let code = authCode.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !code.isEmpty else { return }
        authBusy = true
        authError = nil
        Task {
            do {
                try await client.verifyPhoneCode(code: code)
                authCode = ""
                await refresh()
            } catch {
                authError = error.localizedDescription
            }
            authBusy = false
        }
    }

    func submitTwoFactorAuth() {
        guard !authBusy else { return }
        let pw = authTwoFactorPassword
        guard !pw.isEmpty else { return }
        authBusy = true
        authError = nil
        Task {
            do {
                try await client.submitTwoFactorPassword(password: pw)
                authTwoFactorPassword = ""
                await refresh()
            } catch {
                authError = error.localizedDescription
            }
            authBusy = false
        }
    }

    func cancelAuth() {
        authError = nil
        authCode = ""
        authTwoFactorPassword = ""
        Task {
            try? await client.cancelAuth()
            await refresh()
        }
    }

    // MARK: - Daemon & Drive Actions

    func setLaunchAtLogin(_ enabled: Bool) {
        guard let bin = cliBinaryURL else {
            errorMessage = "Bundled kumod binary not found."
            return
        }
        runAction(label: enabled ? l10n.busyEnableAutostart : l10n.busyDisableAutostart) {
            let proc = Process()
            proc.executableURL = bin
            proc.arguments = ["daemon", enabled ? "install" : "uninstall"]
            let errPipe = Pipe()
            proc.standardError = errPipe
            try proc.run()
            proc.waitUntilExit()
            self.refreshLaunchAgentState()
            if proc.terminationStatus != 0 {
                let errText = String(data: errPipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? "Failed"
                throw NSError(domain: "Kumo", code: Int(proc.terminationStatus), userInfo: [NSLocalizedDescriptionKey: errText])
            }
        }
    }

    func openInFinder() {
        if let mp = status?.mountPoint {
            NSWorkspace.shared.open(URL(fileURLWithPath: mp))
            return
        }
        Task {
            try? await client.invoke(method: "open_finder")
        }
    }

    func toggleMount() {
        guard let status else { return }
        let wasMounted = status.mounted
        let method = wasMounted ? "unmount" : "mount"
        runAction(label: wasMounted ? l10n.busyUnmounting : l10n.busyMounting) {
            try await self.client.invoke(method: method)
            if wasMounted { self.styledMountPoint = nil }
        }
    }

    func syncNow() {
        runAction(label: l10n.busySyncing) {
            try await self.client.invoke(method: "sync")
        }
    }

    func retryConnection() {
        runAction(label: l10n.busyReconnecting) {
            try await self.client.retry()
        }
    }

    func saveProxy() {
        let trimmed = proxyInput.trimmingCharacters(in: .whitespacesAndNewlines)
        let value: String? = trimmed.isEmpty ? nil : trimmed
        runAction(label: value == nil ? l10n.busyClearingProxy : l10n.busyApplyingProxy) {
            try await self.ensureDaemonReady()
            try await self.client.setProxy(value)
            self.proxyInitialized = true
            self.infoMessage = value == nil ? self.l10n.infoDirectConn : self.l10n.infoProxySaved
        }
    }

    func clearProxy() {
        proxyInput = ""
        saveProxy()
    }

    func clearCache() {
        runAction(label: l10n.busyClearingCache) {
            let freed = try await self.client.clearCache()
            let formatted = ByteCountFormatter.string(fromByteCount: Int64(freed), countStyle: .file)
            self.infoMessage = self.l10n.infoCacheFreed(formatted)
        }
    }

    func refreshLogs() {
        Task {
            if daemonReachable, let lines = try? await client.tailLog(lines: 140) {
                logLines = lines
                return
            }
            if let text = try? String(contentsOf: daemonLogURL, encoding: .utf8) {
                logLines = text.components(separatedBy: .newlines).suffix(140)
            } else {
                logLines = ["No daemon log entries yet."]
            }
        }
    }

    func revealLogInFinder() {
        let url = daemonLogURL
        if FileManager.default.fileExists(atPath: url.path) {
            NSWorkspace.shared.activateFileViewerSelecting([url])
        } else {
            NSWorkspace.shared.open(url.deletingLastPathComponent())
        }
    }

    func createOrEnableEncryption() {
        let pw = newVaultPassword
        guard pw.count >= 6 else {
            errorMessage = l10n.errPwShort
            return
        }
        guard pw == confirmVaultPassword else {
            errorMessage = l10n.errPwMismatch
            return
        }
        runAction(label: l10n.busyCreatingVault) {
            try await self.client.enableEncryption(password: pw)
            self.newVaultPassword = ""
            self.confirmVaultPassword = ""
            self.infoMessage = self.l10n.infoVaultCreated
        }
    }

    func unlockEncryption() {
        let pw = unlockPassword
        guard !pw.isEmpty else { return }
        runAction(label: l10n.busyUnlockingVault) {
            try await self.client.unlockEncryption(password: pw)
            self.unlockPassword = ""
            self.infoMessage = self.l10n.infoVaultUnlocked
        }
    }

    func changeEncryptionPassword() {
        let cur = currentVaultPassword
        let next = newVaultPassword
        guard !cur.isEmpty else {
            errorMessage = l10n.errEnterCurrentPw
            return
        }
        guard next.count >= 6 else {
            errorMessage = l10n.errNewPwShort
            return
        }
        guard next == confirmVaultPassword else {
            errorMessage = l10n.errNewPwMismatch
            return
        }
        runAction(label: l10n.busyUpdatingPw) {
            try await self.client.changeEncryptionPassword(current: cur, next: next)
            self.currentVaultPassword = ""
            self.newVaultPassword = ""
            self.confirmVaultPassword = ""
            self.infoMessage = self.l10n.infoPwUpdated
        }
    }

    func setEncryptionEnabled(_ enabled: Bool) {
        runAction(label: enabled ? l10n.busyEnablingEnc : l10n.busyDisablingEnc) {
            try await self.client.toggleEncryption(enabled: enabled)
        }
    }

    func stopDaemon() {
        userStoppedDaemon = true
        runAction(label: l10n.busyStopping) {
            try await self.client.invoke(method: "shutdown")
        }
    }

    private func runAction(label: String, _ work: @escaping () async throws -> Void) {
        guard busyAction == nil else { return }
        busyAction = label
        errorMessage = nil
        infoMessage = nil
        Task {
            do {
                try await work()
                await refresh()
            } catch {
                errorMessage = error.localizedDescription
            }
            busyAction = nil
        }
    }
}
