import Foundation

enum AppLanguage: String, CaseIterable, Identifiable, Sendable {
    case ru
    case en

    var id: String { rawValue }

    var nativeTitle: String {
        switch self {
        case .ru: return "Русский"
        case .en: return "English"
        }
    }

    static func loadSaved() -> AppLanguage {
        if let raw = UserDefaults.standard.string(forKey: "kumo.language"),
           let saved = AppLanguage(rawValue: raw) {
            return saved
        }
        let prefersRussian = Locale.preferredLanguages.first?.lowercased().hasPrefix("ru") == true
        return prefersRussian ? .ru : .en
    }

    func persist() {
        UserDefaults.standard.set(rawValue, forKey: "kumo.language")
    }
}

/// Complete RU / EN UI strings for Kumo.
struct KumoStrings: Sendable {
    let language: AppLanguage

    private func t(_ ru: String, _ en: String) -> String {
        language == .ru ? ru : en
    }

    // Header & status
    var cloudDriveSubtitle: String { t("Облачный диск для macOS", "Cloud Drive for macOS") }
    var accountLinked: String { t("Аккаунт подключён", "Account linked") }
    func cloudChannel(_ title: String) -> String { t("Облако · \(title)", "Cloud · \(title)") }

    var statusOffline: String { t("Офлайн", "Offline") }
    var statusSyncing: String { t("Синхр.", "Syncing") }
    var statusLive: String { t("Онлайн", "Live") }
    var statusConnecting: String { t("Связь…", "Linking") }
    var statusRetrying: String { t("Повтор", "Retrying") }
    var statusSetup: String { t("Вход", "Setup") }
    var statusStandby: String { t("Пауза", "Standby") }

    // Connecting
    func reconnectingIn(_ secs: UInt64) -> String {
        t("Повторное подключение через \(secs) с…", "Reconnecting in \(secs)s…")
    }
    var connectingToTelegram: String { t("Подключение к Telegram…", "Connecting to Telegram…") }
    var directMtproto: String { t("Прямое подключение MTProto", "Direct MTProto connection") }
    var retryNow: String { t("Повторить", "Retry Now") }
    var proxyButton: String { t("Прокси", "Proxy") }

    // Auth prompt in menu
    var signInPrompt: String {
        t(
            "Войдите в Telegram по QR-коду или телефону прямо в Kumo, чтобы подключить облачный диск в Finder.",
            "Sign in with Telegram QR or phone right inside Kumo to mount your cloud drive in Finder."
        )
    }
    var sleepingPrompt: String {
        t(
            "Kumo сейчас спит. Разбудите его, чтобы подключить облачный диск в Finder.",
            "Kumo is resting. Wake it up to mount your private cloud directly in Finder."
        )
    }
    var signInButton: String { t("Войти", "Sign In") }
    var wakeKumo: String { t("Запустить Kumo", "Wake Kumo") }
    var refreshHelp: String { t("Обновить статус", "Refresh status") }

    // Bento & actions
    var filesLabel: String { t("Файлы", "Files") }
    var foldersLabel: String { t("Папки", "Folders") }
    var storedLabel: String { t("Занято", "Stored") }
    var activeTransfers: String { t("Активные передачи", "Active Transfers") }
    func openInFinder(_ name: String) -> String { t("Открыть \(name) в Finder", "Open \(name) in Finder") }
    var ejectButton: String { t("Отключить", "Eject") }
    var mountButton: String { t("Подключить", "Mount") }
    var syncButton: String { t("Синхр.", "Sync") }

    // Vault pill
    var vaultUnlocked: String { t("Хранилище открыто", "Vault Unlocked") }
    var vaultLocked: String { t("Хранилище закрыто", "Vault Locked") }
    var zeroKnowledgeVault: String { t("Шифрование", "Zero-Knowledge Vault") }
    var aesActive: String { t("AES-256-CTR активно", "AES-256-CTR active") }
    var tapToConfigure: String { t("Нажмите для настройки", "Tap to configure") }
    var setUpButton: String { t("Настроить", "Set Up") }
    var vaultPasswordPlaceholder: String { t("Пароль хранилища", "Vault password") }
    var unlockButton: String { t("Открыть", "Unlock") }

    // Footer
    var settingsButton: String { t("Настройки", "Settings") }
    var sleepButton: String { t("Сон", "Sleep") }
    var quitButton: String { t("Выйти", "Quit") }

    // Login Window
    var signInTitle: String { t("Вход в Kumo", "Sign in to Kumo") }
    var signInSubtitle: String {
        t("Приватные каналы Telegram как нативный диск в Finder", "Private Telegram channels, mounted natively in Finder")
    }
    var tabQrCode: String { t("QR-код", "QR Code") }
    var tabPhone: String { t("Телефон", "Phone") }
    var telegramApiKeys: String { t("Ключи Telegram API", "Telegram API Keys") }
    var apiIdPlaceholder: String { t("API ID (число)", "API ID (digits)") }
    var apiHashPlaceholder: String { t("API Hash (32 hex-символа)", "API Hash (32 hex chars)") }
    var addProxyOptional: String { t("Добавить MTProxy / SOCKS5 (необязательно)", "Add MTProxy / SOCKS5 Proxy (optional)") }
    var hideProxyOptional: String { t("Скрыть прокси", "Hide Proxy") }
    var pasteButton: String { t("Вставить", "Paste") }
    var qrInstructions: String {
        t(
            "Откройте Telegram → Настройки → Устройства → Подключить устройство",
            "Open Telegram → Settings → Devices → Link Desktop Device"
        )
    }
    var cancelButton: String { t("Отмена", "Cancel") }
    var backButton: String { t("Назад", "Back") }
    var generatingQr: String { t("Создание QR-кода Telegram…", "Generating Telegram QR code…") }
    var generateQrButton: String { t("Показать QR-код", "Generate QR Code") }
    var changeKeysOrProxy: String { t("Изменить API-ключи или прокси", "Change API Keys or Proxy") }
    var sendCodeButton: String { t("Отправить код в Telegram", "Send Telegram Login Code") }
    var enterCodeTitle: String { t("Введите код входа", "Enter Login Code") }
    var enterCodeSubtitle: String {
        t("Telegram отправил код подтверждения на ваше устройство.", "Telegram sent a verification code to your device.")
    }
    var verifyCodeButton: String { t("Подтвердить код", "Verify Code") }
    var twoFactorTitle: String { t("Облачный пароль (2FA)", "Two-Step Verification") }
    func passwordHint(_ hint: String) -> String { t("Подсказка: \(hint)", "Hint: \(hint)") }
    var twoFactorSubtitle: String {
        t("Введите облачный пароль Telegram для завершения входа.", "Enter your Telegram cloud password to finish signing in.")
    }
    var twoFactorPlaceholder: String { t("Облачный пароль Telegram", "Telegram 2FA password") }
    var unlockAccountButton: String { t("Войти в аккаунт", "Unlock Account") }
    var signedInTitle: String { t("Вход выполнен!", "Signed In!") }
    var mountingDriveSubtitle: String { t("Подключаем ваш диск Kumo в Finder…", "Mounting your Kumo drive in Finder…") }

    // Settings Window
    var checkUpdates: String { t("Проверить обновления…", "Check for Updates…") }
    var automaticUpdates: String { t("Проверять обновления автоматически", "Check for updates automatically") }
    var finderFavorite: String { t("Перетащите папку в «Избранное» Finder", "Drag the folder to Finder Favorites") }
    var recoverFiles: String { t("Открыть восстановленные файлы", "Open recovered files") }
    var tabGeneral: String { t("Основные", "General") }
    var tabNetwork: String { t("Сеть", "Network") }
    var tabVault: String { t("Шифр", "Vault") }
    var tabLogs: String { t("Логи", "Logs") }

    var standingBy: String { t("В ожидании", "Standing by") }
    var storageChannel: String { t("Канал хранилища", "Storage Channel") }
    var linkedChannel: String { t("Привязанный канал", "Linked Channel") }
    var mountPoint: String { t("Точка монтирования", "Mount Point") }
    var languageLabel: String { t("Язык интерфейса", "Interface Language") }
    var languageSubtitle: String { t("Переключается мгновенно без перезапуска", "Switches instantly without restart") }
    var launchAtLogin: String { t("Запускать при входе в macOS", "Launch at Login") }
    var launchAtLoginSubtitle: String {
        t("Автоматически запускать фоновый сервис Kumo", "Automatically wake Kumo when macOS starts")
    }
    var signInOrSwitch: String { t("Войти / сменить аккаунт Telegram", "Sign In / Switch Telegram Account") }

    var connectionStatus: String { t("Состояние подключения", "Connection Status") }
    var daemonSleeping: String { t("Фоновый сервис спит", "Daemon Sleeping") }
    var socks5Title: String { t("Telegram MTProxy / SOCKS5", "Telegram MTProxy / SOCKS5") }
    var socks5Help: String {
        t(
            "Поддерживает ссылки Telegram MTProxy (tg://proxy?... или https://t.me/proxy?..., включая FakeTLS ee...) и socks5://host:port. Оставьте пустым для прямого соединения.",
            "Supports Telegram MTProxy links (tg://proxy?... or https://t.me/proxy?..., including FakeTLS ee...) and socks5://host:port. Leave empty for direct connection."
        )
    }
    var saveAndReconnect: String { t("Сохранить и переподключить", "Save & Reconnect") }
    var directConnection: String { t("Напрямую", "Direct Connection") }

    var vaultCardTitle: String { t("Шифрование AES-256-CTR", "Zero-Knowledge AES-256-CTR Vault") }
    var cloudVault: String { t("Хранилище в облаке", "Cloud Vault") }
    var presentText: String { t("Создано", "Present") }
    var notCreatedText: String { t("Не создано", "Not Created") }
    var keychainLabel: String { t("Связка ключей macOS", "macOS Keychain") }
    var unlockedText: String { t("Разблокировано", "Unlocked") }
    var lockedText: String { t("Заблокировано", "Locked") }
    var encryptNewUploads: String { t("Шифровать новые загрузки", "Encrypt new uploads") }
    var createMasterPwPlaceholder: String { t("Новый мастер-пароль (от 6 символов)", "Create master password (min 6 chars)") }
    var confirmMasterPwPlaceholder: String { t("Повторите мастер-пароль", "Confirm master password") }
    var createVaultButton: String { t("Создать хранилище и включить", "Create Vault & Enable Encryption") }
    var masterVaultPwPlaceholder: String { t("Мастер-пароль хранилища", "Master vault password") }
    var changeMasterPw: String { t("Сменить мастер-пароль", "Change Master Password") }
    var hideMasterPw: String { t("Скрыть смену пароля", "Hide Password Change") }
    var currentPwPlaceholder: String { t("Текущий пароль", "Current password") }
    var newPwPlaceholder: String { t("Новый пароль (от 6 символов)", "New password (min 6 chars)") }
    var confirmNewPwPlaceholder: String { t("Повторите новый пароль", "Confirm new password") }
    var updatePwButton: String { t("Обновить пароль", "Update Password") }
    var connectForVault: String {
        t(
            "Подключите Kumo к Telegram, чтобы создать, открыть или настроить шифрование.",
            "Connect Kumo to Telegram to create, unlock, or manage your encrypted vault."
        )
    }

    func diskReadCache(_ size: String) -> String { t("Дисковый кэш · \(size)", "Disk Read Cache · \(size)") }
    var cacheSubtitle: String {
        t("LRU-кэш чанков для мгновенного QuickLook и перемотки видео", "LRU chunk cache for instant QuickLook & media scrubbing")
    }
    var clearButton: String { t("Очистить", "Clear") }
    var daemonLogTitle: String { t("Журнал сервиса", "Daemon Activity Log") }
    var refreshButton: String { t("Обновить", "Refresh") }
    var revealButton: String { t("Показать", "Reveal") }
    var noLogOutput: String { t("Записей в журнале пока нет.", "No daemon log output yet.") }

    // Action / validation feedback
    var busyStarting: String { t("Запуск Kumo…", "Starting Kumo...") }
    var busyMounting: String { t("Подключение…", "Mounting...") }
    var busyUnmounting: String { t("Отключение…", "Unmounting...") }
    var busySyncing: String { t("Синхронизация…", "Syncing...") }
    var busyReconnecting: String { t("Переподключение…", "Reconnecting...") }
    var busyClearingProxy: String { t("Отключение прокси…", "Clearing proxy...") }
    var busyApplyingProxy: String { t("Применение прокси…", "Applying proxy...") }
    var busyClearingCache: String { t("Очистка кэша…", "Clearing cache...") }
    var busyCreatingVault: String { t("Создание хранилища…", "Creating vault...") }
    var busyUnlockingVault: String { t("Открытие хранилища…", "Unlocking vault...") }
    var busyUpdatingPw: String { t("Обновление пароля…", "Updating password...") }
    var busyEnablingEnc: String { t("Включение шифрования…", "Enabling encryption...") }
    var busyDisablingEnc: String { t("Отключение шифрования…", "Disabling encryption...") }
    var busyStopping: String { t("Остановка…", "Stopping...") }
    var busyEnableAutostart: String { t("Включение автозапуска…", "Enabling launch at login...") }
    var busyDisableAutostart: String { t("Отключение автозапуска…", "Disabling launch at login...") }

    var infoDirectConn: String { t("Переключено на прямое соединение.", "Switched to direct connection.") }
    var infoProxySaved: String { t("Прокси сохранён. Переподключение…", "Proxy saved. Reconnecting...") }
    func infoCacheFreed(_ size: String) -> String { t("Очищено \(size) кэша.", "Freed \(size) of cached chunks.") }
    var infoVaultCreated: String { t("Хранилище создано и сохранено в Keychain.", "Vault created & saved to macOS Keychain.") }
    var infoVaultUnlocked: String { t("Хранилище разблокировано на этом Mac.", "Vault unlocked on this Mac.") }
    var infoPwUpdated: String { t("Пароль хранилища обновлён.", "Vault password updated.") }

    var errEnterPhone: String { t("Введите номер телефона с кодом страны (например +79991234567).", "Enter your phone number with country code (e.g. +79991234567).") }
    var errPwShort: String { t("Пароль должен содержать минимум 6 символов.", "Password must be at least 6 characters.") }
    var errPwMismatch: String { t("Пароли не совпадают.", "Passwords do not match.") }
    var errEnterCurrentPw: String { t("Введите текущий пароль.", "Enter your current password.") }
    var errNewPwShort: String { t("Новый пароль должен содержать минимум 6 символов.", "New password must be at least 6 characters.") }
    var errNewPwMismatch: String { t("Новые пароли не совпадают.", "New passwords do not match.") }
}
