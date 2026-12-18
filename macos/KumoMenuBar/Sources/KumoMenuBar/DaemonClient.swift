import Darwin
import Foundation

enum DaemonClientError: LocalizedError, Sendable {
    case socketPathTooLong
    case connectionFailed(Int32)
    case ioFailed(Int32)
    case emptyResponse
    case rpcError(Int, String)
    case invalidResponse

    var errorDescription: String? {
        switch self {
        case .socketPathTooLong:
            return "Daemon socket path exceeds Unix domain socket limit."
        case .connectionFailed(let code):
            return "Kumo daemon offline (\(String(cString: strerror(code))))."
        case .ioFailed(let code):
            if code == EAGAIN || code == EWOULDBLOCK {
                return "Daemon request timed out — please wait a moment and try again."
            }
            return "IPC I/O error (\(String(cString: strerror(code))))."
        case .emptyResponse:
            return "Daemon returned an empty response."
        case .rpcError(_, let message):
            return message
        case .invalidResponse:
            return "Could not decode daemon JSON-RPC response."
        }
    }
}

private struct RpcRequest<P: Encodable>: Encodable {
    let jsonrpc = "2.0"
    let id = 1
    let method: String
    let params: P
}

private struct EmptyParams: Encodable {}

private struct RpcErrorBody: Decodable {
    let code: Int
    let message: String
}

private struct RpcResponse<R: Decodable>: Decodable {
    let result: R?
    let error: RpcErrorBody?
}

private struct AnyValue: Decodable {}

private struct ClearCacheResult: Decodable, Sendable {
    let freedBytes: UInt64
    enum CodingKeys: String, CodingKey {
        case freedBytes = "freed_bytes"
    }
}

private struct TailLogResult: Decodable, Sendable {
    let lines: [String]
}

/// Synchronous Unix-domain-socket JSON-RPC 2.0 client invoked off the main actor.
struct DaemonClient: Sendable {
    let socketPath: String

    static var defaultSocketPath: String {
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent("Library/Application Support")
        return appSupport.appendingPathComponent("Kumo/daemon.sock").path
    }

    init(socketPath: String = DaemonClient.defaultSocketPath) {
        self.socketPath = socketPath
    }

    func fetchStatus() async throws -> DaemonStatus {
        try await call(method: "status", params: EmptyParams(), responseType: DaemonStatus.self, timeoutSec: 5)
    }

    func invoke(method: String) async throws {
        _ = try await call(method: method, params: EmptyParams(), responseType: AnyValue.self)
    }

    func retry() async throws {
        try await invoke(method: "retry")
    }

    func startQrLogin(apiId: Int?, apiHash: String?, proxyUrl: String?) async throws {
        struct Params: Encodable {
            let apiId: Int?
            let apiHash: String?
            let proxyUrl: String?
            enum CodingKeys: String, CodingKey {
                case apiId = "api_id"
                case apiHash = "api_hash"
                case proxyUrl = "proxy_url"
            }
        }
        _ = try await call(
            method: "auth_qr_start",
            params: Params(apiId: apiId, apiHash: apiHash, proxyUrl: proxyUrl),
            responseType: AnyValue.self
        )
    }

    func requestPhoneCode(apiId: Int?, apiHash: String?, phone: String, proxyUrl: String?) async throws {
        struct Params: Encodable {
            let apiId: Int?
            let apiHash: String?
            let phone: String
            let proxyUrl: String?
            enum CodingKeys: String, CodingKey {
                case apiId = "api_id"
                case apiHash = "api_hash"
                case phone
                case proxyUrl = "proxy_url"
            }
        }
        _ = try await call(
            method: "auth_phone_request",
            params: Params(apiId: apiId, apiHash: apiHash, phone: phone, proxyUrl: proxyUrl),
            responseType: AnyValue.self
        )
    }

    func verifyPhoneCode(code: String) async throws {
        struct Params: Encodable { let code: String }
        _ = try await call(method: "auth_phone_verify", params: Params(code: code), responseType: AnyValue.self)
    }

    func submitTwoFactorPassword(password: String) async throws {
        struct Params: Encodable { let password: String }
        _ = try await call(method: "auth_submit_2fa", params: Params(password: password), responseType: AnyValue.self)
    }

    func cancelAuth() async throws {
        try await invoke(method: "auth_cancel")
    }

    func setProxy(_ url: String?) async throws {
        struct Params: Encodable {
            let proxyUrl: String?
            enum CodingKeys: String, CodingKey { case proxyUrl = "proxy_url" }
        }
        _ = try await call(method: "set_proxy", params: Params(proxyUrl: url), responseType: AnyValue.self)
    }

    func clearCache() async throws -> UInt64 {
        let res = try await call(method: "clear_cache", params: EmptyParams(), responseType: ClearCacheResult.self)
        return res.freedBytes
    }

    func tailLog(lines: Int = 120) async throws -> [String] {
        struct Params: Encodable { let lines: Int }
        let res = try await call(method: "tail_log", params: Params(lines: lines), responseType: TailLogResult.self)
        return res.lines
    }

    func enableEncryption(password: String) async throws {
        struct Params: Encodable { let password: String }
        _ = try await call(method: "encrypt_enable", params: Params(password: password), responseType: AnyValue.self)
    }

    func unlockEncryption(password: String) async throws {
        struct Params: Encodable { let password: String }
        _ = try await call(method: "encrypt_unlock", params: Params(password: password), responseType: AnyValue.self)
    }

    func toggleEncryption(enabled: Bool) async throws {
        struct Params: Encodable { let enabled: Bool }
        _ = try await call(method: "encrypt_toggle", params: Params(enabled: enabled), responseType: AnyValue.self)
    }

    func changeEncryptionPassword(current: String, next: String) async throws {
        struct Params: Encodable {
            let current: String
            let next: String
        }
        _ = try await call(
            method: "encrypt_passwd",
            params: Params(current: current, next: next),
            responseType: AnyValue.self
        )
    }

    private func call<P: Encodable & Sendable, R: Decodable & Sendable>(
        method: String,
        params: P,
        responseType: R.Type,
        timeoutSec: Int = 35
    ) async throws -> R {
        let payload = try JSONEncoder().encode(RpcRequest(method: method, params: params)) + Data([0x0A])
        let path = socketPath

        let rawReply = try await Task.detached(priority: .userInitiated) {
            try Self.sendAndReceive(socketPath: path, payload: payload, timeoutSec: timeoutSec)
        }.value

        let decoded = try JSONDecoder().decode(RpcResponse<R>.self, from: rawReply)
        if let err = decoded.error {
            throw DaemonClientError.rpcError(err.code, err.message)
        }
        guard let result = decoded.result else {
            throw DaemonClientError.invalidResponse
        }
        return result
    }

    private static func sendAndReceive(socketPath: String, payload: Data, timeoutSec: Int) throws -> Data {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw DaemonClientError.connectionFailed(errno)
        }
        defer { Darwin.close(fd) }

        var timeout = timeval(tv_sec: timeoutSec, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = Array(socketPath.utf8)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count < maxLen else {
            throw DaemonClientError.socketPathTooLong
        }

        withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
            ptr.withMemoryRebound(to: UInt8.self, capacity: maxLen) { dest in
                for (i, byte) in pathBytes.enumerated() {
                    dest[i] = byte
                }
                dest[pathBytes.count] = 0
            }
        }

        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
        let connectRes = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, addrLen)
            }
        }
        guard connectRes == 0 else {
            throw DaemonClientError.connectionFailed(errno)
        }

        try payload.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var totalSent = 0
            while totalSent < rawBuf.count {
                let sent = Darwin.write(fd, base.advanced(by: totalSent), rawBuf.count - totalSent)
                if sent <= 0 {
                    throw DaemonClientError.ioFailed(errno)
                }
                totalSent += sent
            }
        }

        var response = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while true {
            let n = Darwin.read(fd, &buffer, buffer.count)
            if n < 0 {
                throw DaemonClientError.ioFailed(errno)
            }
            if n == 0 {
                break
            }
            response.append(contentsOf: buffer[0..<n])
            if response.contains(0x0A) {
                break
            }
        }

        if let nl = response.firstIndex(of: 0x0A) {
            response = response.prefix(upTo: nl)
        }
        guard !response.isEmpty else {
            throw DaemonClientError.emptyResponse
        }
        return response
    }
}
