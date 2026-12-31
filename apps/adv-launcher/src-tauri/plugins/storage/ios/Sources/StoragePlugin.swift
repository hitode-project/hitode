#sourceLocation(file: "tauri-plugin-storage/StoragePlugin.swift", line: 2)
import AVFoundation
import Foundation
import LocalAuthentication
import Tauri
import UIKit
import UniformTypeIdentifiers

private struct CredentialArgs: Decodable {
  let text: String
}

struct FolderArgs: Decodable {
  let uri: String
}

struct PrepareArgs: Decodable {
  let path: String
}

private struct ShareArgs: Decodable {
  let path: String
  let deleteAfterShare: Bool?
}

struct RestoredFolder {
  let original: String
  let path: String
}

struct CopyArgs: Decodable {
  let id: String
  let uri: String
  let dest: String
  let progress: Channel?
}

struct CancelArgs: Decodable {
  let id: String
}

struct Folder: Encodable {
  let uri: String?
  let path: String?
  var managed: Bool?
}

struct Copied: Encodable {
  let path: String
}

private struct FileOptions: Decodable {
  let multiple: Bool?
}

private struct PickedFiles: Encodable {
  let paths: [String]
}

struct PickArgs: Decodable {
  /// Where a copy of the picked folder goes; without it the folder is read in place.
  let dest: String?
}

struct ExportArgs: Decodable {
  let source: String
  let name: String
}

struct Exported: Encodable {
  let label: String
  let path: String
}

struct PickedFile: Encodable {
  let path: String?
}

struct StorageError: LocalizedError {
  let errorDescription: String?
  init(_ message: String) { errorDescription = message }
}

private struct FolderAccessError: LocalizedError {
  var errorDescription: String? { "Folder access is unavailable. Select it again in Files." }
}

/// Files folders are read in place. Bookmarks keep external directories
/// accessible across launches; coordinated reads download cloud files.
class StoragePlugin: Plugin, UIDocumentPickerDelegate {
  private let lock = NSLock()
  private var picking: (invoke: Invoke, dest: URL?)?
  private var exporting: (invoke: Invoke, args: ExportArgs)?
  /// A file pick, told apart from folder picks by its controller.
  private var pickingFile: (picker: UIDocumentPickerViewController, invoke: Invoke)?
  private let bookmarksKey = "hitode.storage.folders"
  private var bookmarks =
    UserDefaults.standard.dictionary(forKey: "hitode.storage.folders") as? [String: Data] ?? [:]
  /// One active security scope per bookmarked directory, held until exit.
  private var picked: [String: URL] = [:]
  private var copying: String?
  private var cancelled: Set<String> = []

  deinit {
    for url in picked.values { url.stopAccessingSecurityScopedResource() }
  }

  @objc public func scanPairingQr(_ invoke: Invoke) {
    guard let camera = AVCaptureDevice.default(for: .video) else {
      invoke.resolve(["status": "unavailable"])
      return
    }
    func presentScanner(_ allowed: Bool) {
      DispatchQueue.main.async {
        guard allowed else {
          invoke.resolve(["status": "denied"])
          return
        }
        guard var presenter = self.manager.viewController else {
          invoke.resolve(["status": "unavailable"])
          return
        }
        while let next = presenter.presentedViewController { presenter = next }
        guard presenter.view.window != nil, !presenter.isBeingDismissed,
              !(presenter is PairingScanner) else {
          invoke.resolve(["status": "unavailable"])
          return
        }
        let scanner = PairingScanner()
        scanner.modalPresentationStyle = .fullScreen
        scanner.camera = camera
        scanner.completion = { status, uri in
          if let uri = uri { invoke.resolve(["status": status, "uri": uri]) }
          else { invoke.resolve(["status": status]) }
        }
        presenter.present(scanner, animated: true)
      }
    }
    switch AVCaptureDevice.authorizationStatus(for: .video) {
    case .authorized: presentScanner(true)
    case .notDetermined: AVCaptureDevice.requestAccess(for: .video, completionHandler: presentScanner)
    default: presentScanner(false)
    }
  }

  @objc public func authorizeCredential(_ invoke: Invoke) {
    guard let reason = try? invoke.parseArgs(CredentialArgs.self).text else {
      invoke.reject("verification")
      return
    }
    let context = LAContext()
    context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { success, _ in
      if success { invoke.resolve() } else { invoke.reject("verification") }
    }
  }

  @objc public func copyCredential(_ invoke: Invoke) {
    guard let value = try? invoke.parseArgs(CredentialArgs.self).text else {
      invoke.reject("clipboard")
      return
    }
    DispatchQueue.main.async {
      UIPasteboard.general.setItems(
        [[UTType.utf8PlainText.identifier: value]],
        options: [.localOnly: true, .expirationDate: Date(timeIntervalSinceNow: 60)]
      )
      invoke.resolve()
    }
  }

  @objc public func shareFile(_ invoke: Invoke) {
    DispatchQueue.main.async {
      do {
        let args = try invoke.parseArgs(ShareArgs.self)
        let url = URL(fileURLWithPath: args.path)
        let temporary = args.deleteAfterShare ?? false
        guard let presenter = self.manager.viewController,
              !temporary || (presenter.viewIfLoaded?.window != nil && presenter.presentedViewController == nil) else {
          if temporary { try FileManager.default.removeItem(at: url) }
          throw StorageError("Cannot present the share sheet")
        }
        let share = UIActivityViewController(activityItems: [url], applicationActivities: nil)
        // Wait for the share sheet to finish so callers (or temporary cleanup) can safely release staged files.
        share.completionWithItemsHandler = { _, _, _, activityError in
          do {
            if temporary { try FileManager.default.removeItem(at: url) }
            if let activityError { throw activityError }
            invoke.resolve()
          } catch {
            invoke.reject(error.localizedDescription)
          }
        }
        if let popover = share.popoverPresentationController {
          let view = presenter.view!
          popover.sourceView = view
          popover.sourceRect = CGRect(x: view.bounds.midX, y: view.bounds.maxY - view.safeAreaInsets.bottom,
                                      width: 1, height: 1)
          popover.permittedArrowDirections = []
        }
        presenter.present(share, animated: true)
      } catch {
        invoke.reject(error.localizedDescription)
      }
    }
  }

  /// iOS has no storage permission: Files grants each picked folder.
  @objc public func storageStatus(_ invoke: Invoke) {
    invoke.resolve(["granted": true])
  }

  @objc public func requestStorage(_ invoke: Invoke) {
    storageStatus(invoke)
  }

  @objc public func pickFolder(_ invoke: Invoke) {
    DispatchQueue.main.async {
      guard self.picking == nil, self.pickingFile == nil, self.exporting == nil else {
        invoke.reject("A picker is already open")
        return
      }
      guard let presenter = self.manager.viewController else {
        invoke.reject("No view controller to present the folder picker")
        return
      }
      let dest: URL?
      do {
        dest = try invoke.parseArgs(PickArgs.self).dest.map { URL(fileURLWithPath: $0) }
      } catch {
        invoke.reject(error.localizedDescription)
        return
      }
      // UIKit asserts when copies are limited to folders, and offers the open
      // folder beside other types only when several items may be picked.
      let picker = UIDocumentPickerViewController(
        forOpeningContentTypes: dest == nil ? [.folder] : [.item, .folder], asCopy: dest != nil)
      picker.delegate = self
      picker.allowsMultipleSelection = dest != nil
      self.picking = (invoke, dest)
      presenter.present(picker, animated: true)
    }
  }

  /// A pairing file or similar plist. Files hands over a private copy, so
  /// no security scope outlives the call.
  @objc public func pickFile(_ invoke: Invoke) {
    DispatchQueue.main.async {
      guard self.picking == nil, self.pickingFile == nil, self.exporting == nil else {
        invoke.reject("A picker is already open")
        return
      }
      guard let presenter = self.manager.viewController else {
        invoke.reject("No view controller to present the file picker")
        return
      }
      let types =
        ["mobiledevicepairing", "mobiledevicepair"].compactMap {
          UTType(filenameExtension: $0, conformingTo: .data)
        } + [.propertyList, .xml, .data]
      let picker = UIDocumentPickerViewController(forOpeningContentTypes: types, asCopy: true)
      picker.delegate = self
      picker.allowsMultipleSelection = (try? invoke.parseArgs(FileOptions.self).multiple) ?? false
      self.pickingFile = (picker, invoke)
      presenter.present(picker, animated: true)
    }
  }

  @objc public func exportFolder(_ invoke: Invoke) {
    DispatchQueue.main.async {
      do {
        guard self.picking == nil, self.pickingFile == nil, self.exporting == nil else {
          throw StorageError("A picker is already open")
        }
        guard let presenter = self.manager.viewController else {
          throw StorageError("No view controller to present the folder picker")
        }
        let args = try invoke.parseArgs(ExportArgs.self)
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.folder], asCopy: false)
        picker.delegate = self
        self.exporting = (invoke, args)
        presenter.present(picker, animated: true)
      } catch {
        invoke.reject(error.localizedDescription)
      }
    }
  }

  private func export(_ invoke: Invoke, _ args: ExportArgs, to parent: URL) {
    do {
      try remember(parent)
    } catch {
      invoke.reject(error.localizedDescription)
      return
    }
    DispatchQueue.global(qos: .userInitiated).async {
      let source = URL(fileURLWithPath: args.source)
      let coordinator = NSFileCoordinator()
      var coordination: NSError?
      var result: Result<Exported, Error>?
      coordinator.coordinate(writingItemAt: parent, options: [], error: &coordination) { directory in
        result = Result {
          let manager = FileManager.default
          let destination = directory.appendingPathComponent(args.name, isDirectory: true)
          let stage = directory.appendingPathComponent(".hitode-export-\(UUID().uuidString)")
          let sourcePath = source.resolvingSymlinksInPath().path + "/"
          let directoryPath = directory.resolvingSymlinksInPath().path + "/"
          guard !directoryPath.hasPrefix(sourcePath) else {
            throw StorageError("Choose a location outside the source")
          }
          defer { try? manager.removeItem(at: stage) }
          try manager.copyItem(at: source, to: stage)
          try manager.moveItem(at: stage, to: destination)
          return Exported(
            label: destination.lastPathComponent,
            path: destination.resolvingSymlinksInPath().path)
        }
      }
      if let coordination = coordination {
        invoke.reject(coordination.localizedDescription)
      } else {
        switch result {
        case .success(let value): invoke.resolve(value)
        case .failure(let error): invoke.reject(error.localizedDescription)
        case nil: invoke.reject("Cannot write to the selected folder")
        }
      }
    }
  }

  public func documentPicker(
    _ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]
  ) {
    if let file = pickingFile, file.picker === controller {
      pickingFile = nil
      if controller.allowsMultipleSelection {
        file.invoke.resolve(PickedFiles(paths: urls.map(\.path)))
      } else {
        file.invoke.resolve(PickedFile(path: urls.first?.path))
      }
      return
    }
    if let export = exporting {
      exporting = nil
      if let url = urls.first { self.export(export.invoke, export.args, to: url) }
      else { export.invoke.resolve(Optional<Exported>.none) }
      return
    }
    guard let (invoke, dest) = picking else { return }
    picking = nil
    guard let url = urls.first else {
      invoke.resolve(Folder(uri: nil, path: nil))
      return
    }
    if let dest = dest {
      DispatchQueue.global(qos: .userInitiated).async {
        StoragePlugin.keep(urls, in: dest, invoke)
      }
      return
    }
    do {
      try remember(url)
    } catch {
      NSLog("Cannot keep access to the picked folder: %@", error.localizedDescription)
      invoke.reject("folder_access_denied")
      return
    }
    DispatchQueue.global(qos: .userInitiated).async {
      do {
        if !StoragePlugin.contained(url) { try StoragePlugin.prepare(url) }
        invoke.resolve(Folder(uri: url.absoluteString, path: url.resolvingSymlinksInPath().path))
      } catch CocoaError.fileReadNoPermission {
        invoke.reject("folder_access_denied")
      } catch {
        invoke.reject(error.localizedDescription)
      }
    }
  }

  public func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
    if let file = pickingFile, file.picker === controller {
      pickingFile = nil
      if controller.allowsMultipleSelection {
        file.invoke.resolve(PickedFiles(paths: []))
      } else {
        file.invoke.resolve(PickedFile(path: nil))
      }
      return
    }
    if let export = exporting {
      exporting = nil
      export.invoke.resolve(Optional<Exported>.none)
      return
    }
    picking?.invoke.resolve(Folder(uri: nil, path: nil))
    picking = nil
  }

  /// Moves the copy Files left in the app's inbox to `dest`. The app owns the
  /// copy, so this needs neither a security scope nor a bookmark.
  private static func keep(_ urls: [URL], in dest: URL, _ invoke: Invoke) {
    let manager = FileManager.default
    defer { urls.forEach { try? manager.removeItem(at: $0) } }
    let directory = try? urls[0].resourceValues(forKeys: [.isDirectoryKey]).isDirectory
    guard urls.count == 1, directory == true else {
      invoke.reject("folder_required")
      return
    }
    let folder = dest.appendingPathComponent(urls[0].lastPathComponent, isDirectory: true)
    do {
      try manager.createDirectory(at: dest, withIntermediateDirectories: true)
      try manager.moveItem(at: urls[0], to: folder)
      invoke.resolve(Folder(uri: folder.absoluteString, path: folder.path, managed: true))
    } catch {
      try? manager.removeItem(at: dest)
      invoke.reject(error.localizedDescription)
    }
  }

  /// Whether `url` lies in this app's own container.
  static func contained(_ url: URL) -> Bool {
    let home = URL(fileURLWithPath: NSHomeDirectory()).resolvingSymlinksInPath().path + "/"
    return url.resolvingSymlinksInPath().path.hasPrefix(home)
  }

  private func remember(_ url: URL) throws {
    if StoragePlugin.contained(url) { return }
    guard url.startAccessingSecurityScopedResource() else {
      throw StorageError("Cannot access this folder. Select it again in Files.")
    }
    do {
      let data = try url.bookmarkData(
        options: .minimalBookmark, includingResourceValuesForKeys: nil, relativeTo: nil)
      lock.lock()
      defer { lock.unlock() }
      let path = url.resolvingSymlinksInPath().path
      let key = picked.first { $0.value.resolvingSymlinksInPath().path == path }?.key ?? path
      picked[key]?.stopAccessingSecurityScopedResource()
      picked[key] = url
      bookmarks[key] = data
      UserDefaults.standard.set(bookmarks, forKey: bookmarksKey)
    } catch {
      url.stopAccessingSecurityScopedResource()
      throw error
    }
  }

  private func restoreAccess() -> [RestoredFolder] {
    lock.lock()
    defer { lock.unlock() }
    for (original, data) in bookmarks where picked[original] == nil {
      do {
        var stale = false
        let url = try URL(
          resolvingBookmarkData: data, options: .withoutUI, relativeTo: nil,
          bookmarkDataIsStale: &stale)
        guard url.startAccessingSecurityScopedResource() else {
          throw StorageError("Cannot restore folder access. Select it again in Files.")
        }
        picked[original] = url
        if stale {
          bookmarks[original] = try url.bookmarkData(
            options: .minimalBookmark, includingResourceValuesForKeys: nil, relativeTo: nil)
          UserDefaults.standard.set(bookmarks, forKey: bookmarksKey)
        }
      } catch {
        NSLog("Cannot restore game folder access: %@", error.localizedDescription)
      }
    }
    return picked.map {
      RestoredFolder(original: $0.key, path: $0.value.resolvingSymlinksInPath().path)
    }
  }

  @objc public func restoreFolders(_ invoke: Invoke) {
    DispatchQueue.global(qos: .userInitiated).async {
      _ = self.restoreAccess()
      invoke.resolve()
    }
  }

  private func folder(_ uri: String) throws -> URL {
    guard let url = URL(string: uri), url.isFileURL else {
      throw StorageError("Invalid folder")
    }
    return try folderAtPath(url.path)
  }

  private func folderAtPath(_ path: String) throws -> URL {
    let url = URL(fileURLWithPath: path)
    if StoragePlugin.contained(url) { return url }
    let roots = restoreAccess()
    // A library entry may name a subdirectory of the folder picked in Files.
    let canonical = url.resolvingSymlinksInPath().path
    for root in roots.sorted(by: { $0.original.count > $1.original.count }) {
      for prefix in [root.original, root.path] {
        if canonical == prefix { return URL(fileURLWithPath: root.path) }
        if canonical.hasPrefix(prefix + "/") {
          return URL(fileURLWithPath: root.path).appendingPathComponent(
            String(canonical.dropFirst(prefix.count + 1)))
        }
      }
    }
    throw FolderAccessError()
  }

  @objc public func prepareFolder(_ invoke: Invoke) {
    DispatchQueue.global(qos: .userInitiated).async {
      do {
        let url = try self.folderAtPath(invoke.parseArgs(PrepareArgs.self).path)
        if !StoragePlugin.contained(url) { try StoragePlugin.prepare(url) }
        invoke.resolve(Copied(path: url.resolvingSymlinksInPath().path))
      } catch is FolderAccessError {
        invoke.reject("launch_folder_access")
      } catch {
        invoke.reject(error.localizedDescription)
      }
    }
  }

  private static func prepare(_ directory: URL) throws {
    for entry in try entries(directory) {
      if entry.directory {
        try prepare(entry.url)
        continue
      }
      var coordination: NSError?
      var failure: Error?
      NSFileCoordinator().coordinate(readingItemAt: entry.url, options: [], error: &coordination) {
        readable in
        do {
          let file = try FileHandle(forReadingFrom: readable)
          try file.close()
        } catch {
          failure = error
        }
      }
      if let error = coordination ?? failure { throw error }
    }
  }

  /// A folder's items under their real names; Files lists an iCloud item
  /// that is not downloaded as a `.name.icloud` placeholder.
  static func entries(_ directory: URL) throws -> [(url: URL, name: String, directory: Bool)] {
    let urls = try FileManager.default.contentsOfDirectory(
      at: directory, includingPropertiesForKeys: [.isDirectoryKey], options: [])
    return try urls.map { url in
      var name = url.lastPathComponent
      var real = url
      if name.hasPrefix("."), name.hasSuffix(".icloud"), name.count > 8 {
        name = String(name.dropFirst().dropLast(7))
        real = directory.appendingPathComponent(name)
      }
      if name.isEmpty || name == "." || name == ".." || name.contains("/") {
        throw StorageError("Invalid source file name")
      }
      let isDirectory = try real.resourceValues(forKeys: [.isDirectoryKey]).isDirectory ?? false
      return (real, name, isDirectory)
    }
  }

  static func size(_ directory: URL) throws -> Int {
    try entries(directory).reduce(0) { total, entry in
      try total
        + (entry.directory
          ? size(entry.url)
          : entry.url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0)
    }
  }

  @objc public func folderSize(_ invoke: Invoke) {
    DispatchQueue.global(qos: .userInitiated).async {
      do {
        invoke.resolve(try StoragePlugin.size(try self.folder(invoke.parseArgs(FolderArgs.self).uri)))
      } catch {
        invoke.reject(error.localizedDescription)
      }
    }
  }

  private func checkCancelled(_ id: String) throws {
    lock.lock()
    defer { lock.unlock() }
    if cancelled.contains(id) { throw StorageError("Import cancelled") }
  }

  private func copy(
    _ source: URL, into directory: URL, id: String, progress: (String, Int) -> Void
  ) throws {
    for entry in try StoragePlugin.entries(source) {
      try checkCancelled(id)
      let dest = directory.appendingPathComponent(entry.name)
      if entry.directory {
        try FileManager.default.createDirectory(at: dest, withIntermediateDirectories: false)
        try copy(entry.url, into: dest, id: id, progress: progress)
        continue
      }
      // A coordinated read waits for iCloud to download the item.
      var coordination: NSError?
      var failure: Error?
      NSFileCoordinator().coordinate(readingItemAt: entry.url, options: [], error: &coordination) {
        readable in
        do {
          try FileManager.default.copyItem(at: readable, to: dest)
          progress(entry.name, try dest.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0)
        } catch {
          failure = error
        }
      }
      if let error = coordination ?? failure { throw error }
    }
  }

  @objc public func copyFolder(_ invoke: Invoke) {
    let args: CopyArgs
    do {
      args = try invoke.parseArgs(CopyArgs.self)
    } catch {
      invoke.reject(error.localizedDescription)
      return
    }
    lock.lock()
    let busy = copying != nil
    if !busy { copying = args.id }
    lock.unlock()
    if busy {
      invoke.reject("A folder import is already running")
      return
    }
    DispatchQueue.global(qos: .userInitiated).async {
      defer {
        self.lock.lock()
        self.copying = nil
        self.cancelled.remove(args.id)
        self.lock.unlock()
      }
      let manager = FileManager.default
      let dest = URL(fileURLWithPath: args.dest)
      var staging: URL?
      do {
        let source = try self.folder(args.uri)
        let name = source.lastPathComponent
        if manager.fileExists(atPath: dest.path) {
          throw StorageError("Import destination already exists")
        }
        let parent = dest.deletingLastPathComponent()
        try manager.createDirectory(at: parent, withIntermediateDirectories: true)
        let temporary = parent.appendingPathComponent(".\(dest.lastPathComponent)-\(UUID().uuidString)")
        staging = temporary
        let root = temporary.appendingPathComponent(name)
        try manager.createDirectory(at: root, withIntermediateDirectories: true)
        var bytes = 0
        var reported = Date.distantPast
        args.progress?.send(["bytes": bytes, "file": name])
        try self.copy(source, into: root, id: args.id) { file, size in
          bytes += size
          if Date().timeIntervalSince(reported) >= 0.1 {
            args.progress?.send(["bytes": bytes, "file": file])
            reported = Date()
          }
        }
        try self.checkCancelled(args.id)
        try manager.moveItem(at: temporary, to: dest)
        staging = nil
        args.progress?.send(["bytes": bytes, "file": name])
        invoke.resolve(Copied(path: dest.appendingPathComponent(name).path))
      } catch {
        if let staging = staging { try? manager.removeItem(at: staging) }
        invoke.reject(error.localizedDescription)
      }
    }
  }

  /// Servers that announce SMB on the local network within three seconds.
  @objc public func findServers(_ invoke: Invoke) {
    DispatchQueue.main.async {
      ServerSearch().start { invoke.resolve(FoundServers(servers: $0)) }
    }
  }

  @objc public func cancelCopy(_ invoke: Invoke) {
    do {
      let id = try invoke.parseArgs(CancelArgs.self).id
      lock.lock()
      cancelled.insert(id)
      lock.unlock()
      invoke.resolve()
    } catch {
      invoke.reject(error.localizedDescription)
    }
  }
}

struct FoundServer: Encodable {
  let name: String
  let host: String
}

struct FoundServers: Encodable {
  let servers: [FoundServer]
}

/// One Bonjour search for `_smb._tcp` on the main run loop.
private class ServerSearch: NSObject, NetServiceBrowserDelegate, NetServiceDelegate {
  private let browser = NetServiceBrowser()
  private var services: [NetService] = []

  func start(_ done: @escaping ([FoundServer]) -> Void) {
    browser.delegate = self
    browser.searchForServices(ofType: "_smb._tcp.", inDomain: "local.")
    // Keeps the search alive until its result is delivered.
    DispatchQueue.main.asyncAfter(deadline: .now() + 3) {
      self.browser.stop()
      let found = self.services.compactMap { service -> FoundServer? in
        guard let full = service.hostName else { return nil }
        let host = full.hasSuffix(".") ? String(full.dropLast()) : full
        // An address without a port means 445.
        return FoundServer(
          name: service.name, host: service.port == 445 ? host : "\(host):\(service.port)")
      }
      self.services.forEach { $0.stop() }
      done(found.sorted { $0.name < $1.name })
    }
  }

  func netServiceBrowser(
    _ browser: NetServiceBrowser, didFind service: NetService, moreComing: Bool
  ) {
    services.append(service)
    service.delegate = self
    service.resolve(withTimeout: 3)
  }
}

@_cdecl("init_plugin_storage")
func initPlugin() -> Plugin {
  return StoragePlugin()
}
