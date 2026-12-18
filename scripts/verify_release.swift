import CryptoKit
import Foundation

func reject(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

guard CommandLine.arguments.count == 4 else {
    reject("Usage: swift verify_release.swift PUBLIC_KEY APPCAST DMG")
}
let args = CommandLine.arguments.map { URL(fileURLWithPath: $0) }
let keyString = try String(contentsOf: args[1], encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
guard let keyData = Data(base64Encoded: keyString) else { reject("Invalid public key") }
let key = try Curve25519.Signing.PublicKey(rawRepresentation: keyData)
let xml = try Data(contentsOf: args[2])
guard let trailer = xml.range(of: Data("<!-- sparkle-signatures:".utf8), options: .backwards),
      let text = String(data: xml[trailer.lowerBound...], encoding: .utf8),
      let line = text.components(separatedBy: "\n").first(where: { $0.hasPrefix("edSignature: ") }),
      let signature = Data(base64Encoded: String(line.dropFirst("edSignature: ".count))),
      key.isValidSignature(signature, for: xml[..<trailer.lowerBound]) else {
    reject("Invalid appcast signature")
}
let doc = try XMLDocument(data: xml)
guard let item = try doc.nodes(forXPath: "//enclosure").first as? XMLElement,
      let sig = item.attribute(forName: "sparkle:edSignature")?.stringValue,
      let dmgSignature = Data(base64Encoded: sig),
      let url = item.attribute(forName: "url")?.stringValue,
      url.hasPrefix("https://github.com/Xuisuki/Kumo/releases/download/"),
      url.hasSuffix("/" + args[3].lastPathComponent) else { reject("Invalid update metadata") }
let image = try Data(contentsOf: args[3], options: .mappedIfSafe)
guard key.isValidSignature(dmgSignature, for: image),
      item.attribute(forName: "length")?.stringValue == String(image.count) else {
    reject("Invalid disk image signature or length")
}
print("Verified Sparkle feed and DMG signatures")
