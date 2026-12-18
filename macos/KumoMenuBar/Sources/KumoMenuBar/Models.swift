import Foundation

struct UserSummary: Codable, Sendable, Equatable {
    let id: String
    let name: String
    let username: String
    let phone: String
}

struct SavedChannel: Codable, Sendable, Equatable {
    let id: String
    let hash: String
    let title: String
}

struct IndexStats: Codable, Sendable, Equatable {
    let files: Int
    let dirs: Int
    let bytes: UInt64

    static let empty = IndexStats(files: 0, dirs: 0, bytes: 0)
}

struct EncryptionStatus: Codable, Sendable, Equatable {
    let enabled: Bool
    let vaultExists: Bool
    let unlocked: Bool

    enum CodingKeys: String, CodingKey {
        case enabled
        case vaultExists = "vault_exists"
        case unlocked
    }

    static let empty = EncryptionStatus(enabled: false, vaultExists: false, unlocked: false)
}

struct ActiveTransfer: Codable, Sendable, Identifiable, Equatable {
    let id: String
    let kind: String
    let path: String
    let doneBytes: UInt64
    let totalBytes: UInt64

    enum CodingKeys: String, CodingKey {
        case id
        case kind
        case path
        case doneBytes = "done_bytes"
        case totalBytes = "total_bytes"
    }

    var progress: Double {
        guard totalBytes > 0 else { return 0 }
        return min(1.0, Double(doneBytes) / Double(totalBytes))
    }

    var filename: String {
        (path as NSString).lastPathComponent
    }

    var formattedBytes: String {
        let done = ByteCountFormatter.string(fromByteCount: Int64(doneBytes), countStyle: .file)
        let total = ByteCountFormatter.string(fromByteCount: Int64(totalBytes), countStyle: .file)
        return "\(done) / \(total)"
    }
}

struct QrState: Codable, Sendable, Equatable {
    let active: Bool
    let stage: String
    let url: String?
    let expiresMs: Int64?
    let needsPassword: Bool
    let passwordHint: String?
    let error: String?

    enum CodingKeys: String, CodingKey {
        case active
        case stage
        case url
        case expiresMs = "expires_ms"
        case needsPassword = "needs_password"
        case passwordHint = "password_hint"
        case error
    }

    static let empty = QrState(
        active: false,
        stage: "idle",
        url: nil,
        expiresMs: nil,
        needsPassword: false,
        passwordHint: nil,
        error: nil
    )

    init(
        active: Bool,
        stage: String,
        url: String?,
        expiresMs: Int64?,
        needsPassword: Bool,
        passwordHint: String?,
        error: String?
    ) {
        self.active = active
        self.stage = stage
        self.url = url
        self.expiresMs = expiresMs
        self.needsPassword = needsPassword
        self.passwordHint = passwordHint
        self.error = error
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        stage = try c.decodeIfPresent(String.self, forKey: .stage) ?? "idle"
        url = try c.decodeIfPresent(String.self, forKey: .url)
        expiresMs = try c.decodeIfPresent(Int64.self, forKey: .expiresMs)
        needsPassword = try c.decodeIfPresent(Bool.self, forKey: .needsPassword) ?? false
        passwordHint = try c.decodeIfPresent(String.self, forKey: .passwordHint)
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }
}

struct DaemonStatus: Codable, Sendable, Equatable {
    let phase: String
    let apiConfigured: Bool
    let connected: Bool
    let mounted: Bool
    let mountPoint: String?
    let nfsPort: UInt16?
    let user: UserSummary?
    let channel: SavedChannel?
    let stats: IndexStats
    let encryption: EncryptionStatus
    let transfers: [ActiveTransfer]
    let syncing: Bool
    let lastSyncMs: Int64?
    let qr: QrState
    let lastError: String?
    let retryInSecs: UInt64?
    let proxyUrl: String?
    let cacheBytes: UInt64

    enum CodingKeys: String, CodingKey {
        case phase
        case apiConfigured = "api_configured"
        case connected
        case mounted
        case mountPoint = "mount_point"
        case nfsPort = "nfs_port"
        case user
        case channel
        case stats
        case encryption
        case transfers
        case syncing
        case lastSyncMs = "last_sync_ms"
        case qr
        case lastError = "last_error"
        case retryInSecs = "retry_in_secs"
        case proxyUrl = "proxy_url"
        case cacheBytes = "cache_bytes"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        connected = try c.decode(Bool.self, forKey: .connected)
        mounted = try c.decode(Bool.self, forKey: .mounted)
        phase = try c.decodeIfPresent(String.self, forKey: .phase) ?? (mounted ? "mounted" : (connected ? "connected" : "starting"))
        apiConfigured = try c.decodeIfPresent(Bool.self, forKey: .apiConfigured) ?? false
        mountPoint = try c.decodeIfPresent(String.self, forKey: .mountPoint)
        nfsPort = try c.decodeIfPresent(UInt16.self, forKey: .nfsPort)
        user = try c.decodeIfPresent(UserSummary.self, forKey: .user)
        channel = try c.decodeIfPresent(SavedChannel.self, forKey: .channel)
        stats = try c.decodeIfPresent(IndexStats.self, forKey: .stats) ?? .empty
        encryption = try c.decodeIfPresent(EncryptionStatus.self, forKey: .encryption) ?? .empty
        transfers = try c.decodeIfPresent([ActiveTransfer].self, forKey: .transfers) ?? []
        syncing = try c.decodeIfPresent(Bool.self, forKey: .syncing) ?? false
        lastSyncMs = try c.decodeIfPresent(Int64.self, forKey: .lastSyncMs)
        qr = try c.decodeIfPresent(QrState.self, forKey: .qr) ?? .empty
        lastError = try c.decodeIfPresent(String.self, forKey: .lastError)
        retryInSecs = try c.decodeIfPresent(UInt64.self, forKey: .retryInSecs)
        proxyUrl = try c.decodeIfPresent(String.self, forKey: .proxyUrl)
        cacheBytes = try c.decodeIfPresent(UInt64.self, forKey: .cacheBytes) ?? 0
    }
}
