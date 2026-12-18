import AppKit
import Observation
import Sparkle

@MainActor
@Observable
final class UpdateManager: NSObject, SPUUpdaterDelegate {
    static var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? ""
    }

    @ObservationIgnored private var controller: SPUStandardUpdaterController!
    @ObservationIgnored private var observation: NSKeyValueObservation?
    private(set) var canCheck = false
    var automatic = false {
        didSet {
            if controller.updater.automaticallyChecksForUpdates != automatic {
                controller.updater.automaticallyChecksForUpdates = automatic
            }
        }
    }

    override init() {
        super.init()
        controller = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: self, userDriverDelegate: nil)
        automatic = controller.updater.automaticallyChecksForUpdates
        observation = controller.updater.observe(\.canCheckForUpdates, options: [.initial, .new]) { [weak self] _, change in
            let ready = change.newValue ?? false
            Task { @MainActor in self?.canCheck = ready }
        }
    }

    func check() {
        controller.checkForUpdates(nil)
    }

    func updater(_ updater: SPUUpdater, shouldPostponeRelaunchForUpdate item: SUAppcastItem,
                 untilInvokingBlock installHandler: @escaping () -> Void) -> Bool {
        Task { @MainActor in
            let client = DaemonClient()
            while FileManager.default.fileExists(atPath: client.socketPath) {
                do {
                    try await client.invoke(method: "prepare_update")
                    break
                } catch {
                    if !FileManager.default.fileExists(atPath: client.socketPath) { break }
                    let alert = NSAlert(error: error)
                    alert.addButton(withTitle: "Retry")
                    alert.addButton(withTitle: "Later")
                    if alert.runModal() != .alertFirstButtonReturn { return }
                }
            }
            installHandler()
        }
        return true
    }
}
