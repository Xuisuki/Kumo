import SwiftUI

@main
struct KumoApp: App {
    @State private var appState: AppState

    init() {
        let state = AppState()
        state.startPolling()
        _appState = State(initialValue: state)
    }

    var body: some Scene {
        MenuBarExtra {
            MenuBarView(appState: appState)
        } label: {
            Image(nsImage: MenuBarIcon.image(for: appState.menuBarIconState))
                .accessibilityLabel("Kumo")
        }
        .menuBarExtraStyle(.window)

        Window("Sign in to Kumo", id: "login") {
            LoginView(appState: appState)
        }
        .windowStyle(.hiddenTitleBar)
        .windowResizability(.contentSize)

        Window("Kumo Settings", id: "settings") {
            SettingsView(appState: appState)
        }
        .windowStyle(.hiddenTitleBar)
        .windowResizability(.contentSize)
    }
}
