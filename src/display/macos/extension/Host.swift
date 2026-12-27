import Foundation
import IOSurface

// The containing app has no UI. Its preflight exercises the installed OS's
// private codecs against the actual signed resources before changing a desktop.
@main
struct Host {
  static func main() {
    guard CommandLine.arguments.dropFirst() == ["--check"] else { return }
    do {
      guard
        let bundle = Bundle(
          url: Bundle.main.bundleURL.appendingPathComponent("Contents/Extensions/Wallpaper.appex"))
      else {
        throw WallpaperError.invalidPayload("extension")
      }
      _ = try WallpaperKit.interface()
      let provider = try Provider(bundle: bundle)
      var replies: [NSError?] = []
      provider.handleNotification("SignificantTimeChangeNotification") { replies.append($0) }
      guard replies.count == 1, replies[0] == nil else {
        throw WallpaperError.invalidPayload("notification reply")
      }
      var valid = false
      provider.settings("desktop" as NSString) { settings, _ in valid = settings != nil }
      guard valid else { throw WallpaperError.invalidPayload("settings") }
      provider.snapshot("desktop" as NSString) { snapshot, _ in
        valid =
          snapshot.flatMap {
            Mirror(reflecting: $0).descendant("rawValue", "surface") as? IOSurface
          } != nil
      }
      guard valid else { throw WallpaperError.invalidPayload("snapshot") }
    } catch {
      FileHandle.standardError.write(Data("Wallpaper preflight failed: \(error)\n".utf8))
      exit(1)
    }
  }
}
