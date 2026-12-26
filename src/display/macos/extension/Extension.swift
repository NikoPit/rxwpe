import ExtensionFoundation
import Foundation
import Security

@main
struct WallpaperExtension: AppExtension {
  var configuration: some AppExtensionConfiguration { WallpaperConfiguration() }
}

struct WallpaperConfiguration: AppExtensionConfiguration {
  // ExtensionKit supplies a BoardServices connection. Setting an XPC signing
  // requirement directly on this wrapper crashes Foundation on macOS 26.
  private nonisolated func isWallpaperAgent(_ connection: NSXPCConnection) -> Bool {
    guard connection.responds(to: #selector(getter: NSXPCConnection.auditToken)) else {
      return false
    }
    let token = withUnsafeBytes(of: connection.auditToken) { Data($0) }
    let attributes = [kSecGuestAttributeAudit: token] as CFDictionary
    let rule = "anchor apple and identifier \"com.apple.wallpaper.agent\"" as CFString
    var code: SecCode?
    var requirement: SecRequirement?
    guard SecCodeCopyGuestWithAttributes(nil, attributes, [], &code) == errSecSuccess, let code,
      SecRequirementCreateWithString(rule, [], &requirement) == errSecSuccess, let requirement
    else { return false }
    return SecCodeCheckValidity(code, [], requirement) == errSecSuccess
  }

  nonisolated func accept(connection: NSXPCConnection) -> Bool {
    guard isWallpaperAgent(connection) else {
      log.error("Rejected unverified wallpaper connection")
      return false
    }
    do {
      connection.exportedInterface = try WallpaperKit.interface()
      connection.exportedObject = try Provider(bundle: .main)
      connection.resume()
      return true
    } catch {
      log.error("Cannot initialize wallpaper: \(String(describing: error), privacy: .public)")
      return false
    }
  }
}
