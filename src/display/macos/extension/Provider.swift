import CoreVideo
import Foundation
import IOSurface
import ImageIO
import os

// Subset used by WallpaperAgent for a single local desktop selection.
@objc protocol DesktopProvider {
  @objc(acquireWithId:request:reply:)
  func acquire(_ id: NSObject, request: NSObject, reply: @escaping (Any?, NSError?) -> Void)
  @objc(updateWithId:request:reply:)
  func update(_ id: NSObject, request: NSObject, reply: @escaping (NSError?) -> Void)
  @objc(invalidateWithId:reply:)
  func invalidate(_ id: NSObject, reply: @escaping (NSError?) -> Void)
  @objc(snapshotWithId:reply:)
  func snapshot(_ id: NSObject, reply: @escaping (Any?, NSError?) -> Void)
  @objc(provideSettingsViewModelsWithContentTypes:reply:)
  func settings(_ types: NSObject, reply: @escaping (Any?, NSError?) -> Void)
  @objc(selectedChoicesDidChangeFor:reply:)
  func selected(_ ids: NSObject, reply: @escaping (NSError?) -> Void)
  @objc(handleNotificationWithNamed:reply:)
  func handleNotification(_ name: NSString, reply: @escaping (NSError?) -> Void)
  @objc(isChoiceDownloadedWith:reply:)
  func downloaded(_ id: NSObject, reply: @escaping (NSNumber?, NSError?) -> Void)
}

enum WallpaperError: Error {
  case missingAPI(String)
  case invalidPayload(String)
}

let log = Logger(subsystem: "org.rxwpe.wallpaper", category: "provider")

enum WallpaperKit {
  static let loaded =
    dlopen(
      "/System/Library/PrivateFrameworks/WallpaperExtensionKit.framework/WallpaperExtensionKit",
      RTLD_NOW | RTLD_LOCAL) != nil

  static func interface() throws -> NSXPCInterface {
    guard loaded,
      let api = NSProtocolFromString("WallpaperExtensionKit.WallpaperExtensionXPCProtocol")
    else { throw WallpaperError.missingAPI("WallpaperExtensionKit") }
    // Use the framework's reply block signatures. Foundation rejects even
    // ABI-compatible substitutes such as NSObject for WallpaperRemoteContextXPC.
    let interface = NSXPCInterface(with: api)
    func allow(_ selector: Selector, _ index: Int, _ reply: Bool, _ name: String) throws {
      guard protocol_getMethodDescription(api, selector, true, true).name != nil,
        let cls = NSClassFromString(name)
      else { throw WallpaperError.missingAPI(name) }
      let allowed = NSSet(object: cls) as! Set<AnyHashable>
      interface.setClasses(allowed, for: selector, argumentIndex: index, ofReply: reply)
    }
    for selector in [
      #selector(DesktopProvider.acquire), #selector(DesktopProvider.update),
      #selector(DesktopProvider.invalidate), #selector(DesktopProvider.snapshot),
    ] {
      try allow(selector, 0, false, "WallpaperIDXPC")
    }
    try allow(#selector(DesktopProvider.acquire), 1, false, "WallpaperCreationRequestXPC")
    try allow(#selector(DesktopProvider.acquire), 0, true, "WallpaperRemoteContextXPC")
    try allow(#selector(DesktopProvider.update), 1, false, "WallpaperUpdateRequestXPC")
    try allow(#selector(DesktopProvider.snapshot), 0, true, "WallpaperSnapshotXPC")
    try allow(#selector(DesktopProvider.settings), 0, false, "WallpaperContentTypeSetXPC")
    try allow(#selector(DesktopProvider.settings), 0, true, "WallpaperSettingsViewModelsXPC")
    try allow(#selector(DesktopProvider.selected), 0, false, "WallpaperChoiceIDsXPC")
    try allow(#selector(DesktopProvider.handleNotification), 0, false, "NSString")
    try allow(#selector(DesktopProvider.downloaded), 0, false, "WallpaperChoiceIDXPC")
    return interface
  }

  // Let the framework decode its own Swift boxes. No object layout assumptions.
  static func box<T: Encodable>(_ value: T, key: String, type: String) throws -> NSObject {
    guard loaded, let cls = NSClassFromString(type) as? NSSecureCoding.Type,
      cls.supportsSecureCoding
    else { throw WallpaperError.missingAPI(type) }
    let encoder = NSKeyedArchiver(requiringSecureCoding: true)
    try encoder.encodeEncodable(value, forKey: key)
    encoder.finishEncoding()
    let decoder = try NSKeyedUnarchiver(forReadingFrom: encoder.encodedData)
    decoder.decodingFailurePolicy = .setErrorAndReturn
    defer { decoder.finishDecoding() }
    guard let result = cls.init(coder: decoder) as? NSObject, decoder.error == nil else {
      throw decoder.error ?? WallpaperError.invalidPayload(type)
    }
    return result
  }
}

// The snapshot is requested for system previews. Live frames stay on the
// renderer's Metal layer and do not pass through the extension process.
private final class SnapshotCoder: NSXPCCoder {
  let surface: IOSurface

  init(poster: URL) throws {
    guard let source = CGImageSourceCreateWithURL(poster as CFURL, nil),
      let image = CGImageSourceCreateImageAtIndex(source, 0, nil),
      let surface = IOSurface(properties: [
        .width: image.width, .height: image.height, .bytesPerElement: 4,
        .pixelFormat: kCVPixelFormatType_32BGRA,
      ]),
      surface.lock(options: [], seed: nil) == 0
    else { throw WallpaperError.invalidPayload("poster") }
    defer { surface.unlock(options: [], seed: nil) }
    guard
      let ctx = CGContext(
        data: surface.baseAddress, width: image.width, height: image.height,
        bitsPerComponent: 8, bytesPerRow: surface.bytesPerRow,
        space: CGColorSpace(name: CGColorSpace.sRGB)!,
        bitmapInfo: CGBitmapInfo.byteOrder32Little.rawValue
          | CGImageAlphaInfo.premultipliedFirst.rawValue)
    else { throw WallpaperError.invalidPayload("bitmap") }
    ctx.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
    self.surface = surface
    super.init()
  }

  @objc(decodeXPCObjectForKey:) func read(forKey key: String) -> xpc_object_t? {
    key == "surface" ? IOSurfaceCreateXPCObject(surface) : nil
  }
}

final class Provider: NSObject, DesktopProvider {
  private let context: NSObject
  private let ready: String
  private let poster: URL

  init(bundle: Bundle) throws {
    guard let id = bundle.object(forInfoDictionaryKey: "RxwpeContext") as? UInt32, id != 0,
      let session = bundle.object(forInfoDictionaryKey: "RxwpeSession") as? String,
      let url = bundle.url(forResource: "poster", withExtension: "png")
    else { throw WallpaperError.invalidPayload("session") }
    context = try WallpaperKit.box(id, key: "UInt32", type: "WallpaperRemoteContextXPC")
    ready = "org.rxwpe.wallpaper." + session
    poster = url
  }

  func acquire(_ id: NSObject, request: NSObject, reply: @escaping (Any?, NSError?) -> Void) {
    reply(context, nil)
    let status = notify_post(ready)
    log.notice("Shared Metal context acquired, notify status \(status)")
  }

  func snapshot(_ id: NSObject, reply: @escaping (Any?, NSError?) -> Void) {
    do {
      let coder = try SnapshotCoder(poster: poster)
      guard let cls = NSClassFromString("WallpaperSnapshotXPC") as? NSSecureCoding.Type,
        let snapshot = cls.init(coder: coder)
      else { throw WallpaperError.missingAPI("WallpaperSnapshotXPC") }
      reply(snapshot, nil)
    } catch { reply(nil, error as NSError) }
  }

  // This selection is scoped to the running player. Do not offer a stale
  // context as a wallpaper the user can manually select in System Settings.
  func settings(_ types: NSObject, reply: @escaping (Any?, NSError?) -> Void) {
    do {
      reply(
        try WallpaperKit.box(
          [String: String](), key: "WallpaperSettingsViewModels",
          type: "WallpaperSettingsViewModelsXPC"), nil)
    } catch { reply(nil, error as NSError) }
  }
  func invalidate(_ id: NSObject, reply: @escaping (NSError?) -> Void) { reply(nil) }
  func update(_ id: NSObject, request: NSObject, reply: @escaping (NSError?) -> Void) { reply(nil) }
  func selected(_ ids: NSObject, reply: @escaping (NSError?) -> Void) { reply(nil) }
  // WallpaperAgent broadcasts time changes. The player owns the animation clock.
  func handleNotification(_ name: NSString, reply: @escaping (NSError?) -> Void) { reply(nil) }
  func downloaded(_ id: NSObject, reply: @escaping (NSNumber?, NSError?) -> Void) {
    reply(true, nil)
  }
}
