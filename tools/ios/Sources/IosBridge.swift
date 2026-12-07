import AVFoundation
import CoreText
import Darwin
import Foundation
import Metal
import ObjectiveC
import os
import UIKit
import UniformTypeIdentifiers

private let iosTextTraitNone: @convention(c) (UnsafeRawPointer, Selector) -> Int = { _, _ in
    UITextAutocapitalizationType.none.rawValue
}
private let iosTextTraitNo: @convention(c) (UnsafeRawPointer, Selector) -> Int = { _, _ in
    UITextAutocorrectionType.no.rawValue
}

/// Native UIKit/AVFoundation bridge called from Rust (`crates/rustudio-core/src/ios_ffi.rs`).
private final class RustudioIosBridge: NSObject {
    static let shared = RustudioIosBridge()

    private let lock = NSLock()
    private var cachedSafeInsets: (Float, Float, Float, Float) = (0, 0, 0, 0)
    private var cachedIsIpad: Bool?
    private var imeHeightDp: Float = 0.0
    private var imeWasVisible = false
    private var inputBlurred = false
    private var textTraitsInstalled = false
    private var lastMemoryWarning: Date?
    private var pendingOpenPaths: [String] = []
    private var activeScopedURLs: [URL] = []
    private var activePickerDelegate: DocumentPickerCoordinator?

    func install() {
        if Thread.isMainThread {
            let pad = UIDevice.current.userInterfaceIdiom == .pad
            lock.lock()
            cachedIsIpad = pad
            lock.unlock()
        }
        configureAudioSession()
        installObservers()
        ensureDocumentsDir()
        scanInbox()
    }

    func isIpad() -> Bool {
        lock.lock()
        if let cached = cachedIsIpad {
            lock.unlock()
            return cached
        }
        lock.unlock()
        if Thread.isMainThread {
            let pad = UIDevice.current.userInterfaceIdiom == .pad
            lock.lock()
            cachedIsIpad = pad
            lock.unlock()
            return pad
        }
        // Never call DispatchQueue.main.sync here: the main thread may be
        // blocked joining a worker thread (such as `ios-shader` during startup).
        var size = 0
        sysctlbyname("hw.machine", nil, &size, nil, 0)
        if size > 0 {
            var buf = [CChar](repeating: 0, count: size)
            if sysctlbyname("hw.machine", &buf, &size, nil, 0) == 0 {
                return String(cString: buf).hasPrefix("iPad")
            }
        }
        return false
    }

    private func ensureDocumentsDir() {
        guard let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first else {
            return
        }
        try? FileManager.default.createDirectory(at: docs, withIntermediateDirectories: true)
    }

    private func configureAudioSession() {
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
        try? session.setActive(true)
    }

    private func installObservers() {
        let nc = NotificationCenter.default

        nc.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            guard
                let typeRaw = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt,
                let type = AVAudioSession.InterruptionType(rawValue: typeRaw),
                type == .ended
            else { return }
            self?.configureAudioSession()
        }

        nc.addObserver(
            forName: UIResponder.keyboardWillChangeFrameNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            guard let self else { return }
            guard let rawEndFrame = note.userInfo?[UIResponder.keyboardFrameEndUserInfoKey] as? CGRect else {
                return
            }
            let win = self.activeWindow()
            let endFrame = win?.convert(rawEndFrame, from: nil) ?? rawEndFrame
            let screenHeight = win?.bounds.height ?? UIScreen.main.bounds.height
            let visibleHeight = max(0.0, Float(screenHeight - endFrame.origin.y))
            self.lock.lock()
            let wasVisible = self.imeWasVisible
            self.imeHeightDp = visibleHeight
            self.imeWasVisible = visibleHeight > 40.0
            if self.imeWasVisible {
                self.inputBlurred = false
            } else if wasVisible {
                self.inputBlurred = true
            }
            self.lock.unlock()
        }

        nc.addObserver(
            forName: UIResponder.keyboardWillHideNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self else { return }
            self.lock.lock()
            if self.imeWasVisible {
                self.inputBlurred = true
            }
            self.imeHeightDp = 0.0
            self.imeWasVisible = false
            self.lock.unlock()
        }

        nc.addObserver(
            forName: UIApplication.didReceiveMemoryWarningNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self else { return }
            self.lock.lock()
            self.lastMemoryWarning = Date()
            self.lock.unlock()
        }

        nc.addObserver(
            forName: UIApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            self?.configureTextInputTraitsIfNeeded()
            self?.scanInbox()
        }
    }

    /// Disables iOS autocorrect, auto-capitalization, spellcheck, smart quotes,
    /// smart dashes, and smart insert/delete on winit's `WinitView` so Luau
    /// scripts, identifiers, and chat inputs aren't mangled by the OS keyboard.
    func configureTextInputTraitsIfNeeded() {
        guard Thread.isMainThread, !textTraitsInstalled else { return }
        guard let root = activeWindow()?.rootViewController?.view else { return }
        textTraitsInstalled = true
        let cls: AnyClass = type(of: root)
        let noneImp = unsafeBitCast(iosTextTraitNone, to: IMP.self)
        let noImp = unsafeBitCast(iosTextTraitNo, to: IMP.self)
        class_replaceMethod(cls, Selector(("autocapitalizationType")), noneImp, "q@:")
        class_replaceMethod(cls, Selector(("autocorrectionType")), noImp, "q@:")
        class_replaceMethod(cls, Selector(("spellCheckingType")), noImp, "q@:")
        class_replaceMethod(cls, Selector(("smartQuotesType")), noImp, "q@:")
        class_replaceMethod(cls, Selector(("smartDashesType")), noImp, "q@:")
        class_replaceMethod(cls, Selector(("smartInsertDeleteType")), noImp, "q@:")
        if root.isFirstResponder {
            root.reloadInputViews()
        }
    }

    private func scanInbox() {
        guard let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first else {
            return
        }
        let inbox = docs.appendingPathComponent("Inbox", isDirectory: true)
        guard let items = try? FileManager.default.contentsOfDirectory(
            at: inbox,
            includingPropertiesForKeys: nil,
            options: [.skipsHiddenFiles]
        ) else { return }

        let importedDir = docs.appendingPathComponent("Imported", isDirectory: true)
        try? FileManager.default.createDirectory(at: importedDir, withIntermediateDirectories: true)

        for src in items {
            let ext = src.pathExtension.lowercased()
            guard ["rbxl", "rbxlx", "rbxm", "rbxmx"].contains(ext) else { continue }
            var dest = importedDir.appendingPathComponent(src.lastPathComponent)
            if FileManager.default.fileExists(atPath: dest.path) {
                let stem = src.deletingPathExtension().lastPathComponent
                let stamp = Int(Date().timeIntervalSince1970)
                dest = importedDir.appendingPathComponent("\(stem)-\(stamp).\(ext)")
            }
            if (try? FileManager.default.moveItem(at: src, to: dest)) != nil {
                lock.lock()
                pendingOpenPaths.append(dest.path)
                lock.unlock()
            }
        }
    }

    func activeWindow() -> UIWindow? {
        for scene in UIApplication.shared.connectedScenes {
            guard let windowScene = scene as? UIWindowScene else { continue }
            if let key = windowScene.windows.first(where: { $0.isKeyWindow }) {
                return key
            }
            if let first = windowScene.windows.first {
                return first
            }
        }
        return nil
    }

    func topViewController() -> UIViewController? {
        guard var vc = activeWindow()?.rootViewController else { return nil }
        while let presented = vc.presentedViewController {
            vc = presented
        }
        return vc
    }

    func safeInsets() -> (Float, Float, Float, Float) {
        if Thread.isMainThread {
            configureTextInputTraitsIfNeeded()
            if let win = activeWindow() {
                let insets = win.safeAreaInsets
                var l = Float(insets.left)
                let t = Float(insets.top)
                var r = Float(insets.right)
                let b = Float(insets.bottom)
                // iOS reports symmetrical horizontal safe-area insets in landscape
                // (e.g. 47-59pt on both left and right) even though the notch /
                // Dynamic Island is only on one edge. Keep full clearance on the
                // hardware-cutout edge and trim the opposite edge to 8pt so HUD
                // bars and docked drawers sit cleanly near the screen edge.
                // (`play_safe_insets_dp` still takes `l.max(r)` for symmetrical
                // Roblox Play mode.)
                if l > 24.0 && r > 24.0 && abs(l - r) < 4.0 {
                    switch win.windowScene?.interfaceOrientation {
                    case .landscapeRight:
                        // Top of phone (notch/Dynamic Island) is on the left edge.
                        r = min(r, 8.0)
                    case .landscapeLeft:
                        // Top of phone (notch/Dynamic Island) is on the right edge.
                        l = min(l, 8.0)
                    default:
                        break
                    }
                }
                let cur = (l, t, r, b)
                lock.lock()
                cachedSafeInsets = cur
                lock.unlock()
                return cur
            }
        }
        lock.lock()
        defer { lock.unlock() }
        return cachedSafeInsets
    }

    func imeHeight() -> Float {
        lock.lock()
        defer { lock.unlock() }
        return imeHeightDp
    }

    func takeInputBlurred() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        let v = inputBlurred
        inputBlurred = false
        return v
    }

    func lowMemory() -> Bool {
        let avail = os_proc_available_memory()
        if avail > 0 && avail < 160 * 1024 * 1024 {
            return true
        }
        lock.lock()
        defer { lock.unlock() }
        // Consume each UIApplicationDidReceiveMemoryWarningNotification once
        // instead of keeping it latched true for 15s (which triggered repeated
        // stop-the-world GC/cache trims every 5s even with 600+ MiB free).
        if lastMemoryWarning != nil {
            lastMemoryWarning = nil
            return true
        }
        return false
    }

    func takePendingOpenPath() -> String? {
        lock.lock()
        defer { lock.unlock() }
        guard !pendingOpenPaths.isEmpty else { return nil }
        return pendingOpenPaths.removeFirst()
    }

    func retainScopedURL(_ url: URL) -> String {
        _ = url.startAccessingSecurityScopedResource()
        lock.lock()
        activeScopedURLs.append(url)
        lock.unlock()
        if FileManager.default.isReadableFile(atPath: url.path) {
            return url.path
        }
        // Fallback: copy into Documents/Imported so Rust can open it cleanly.
        if let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first {
            let imported = docs.appendingPathComponent("Imported", isDirectory: true)
            try? FileManager.default.createDirectory(at: imported, withIntermediateDirectories: true)
            let dest = imported.appendingPathComponent(url.lastPathComponent)
            try? FileManager.default.removeItem(at: dest)
            if (try? FileManager.default.copyItem(at: url, to: dest)) != nil {
                return dest.path
            }
        }
        return url.path
    }

    func showKeyboard() {
        lock.lock()
        inputBlurred = false
        lock.unlock()
        DispatchQueue.main.async {
            self.configureTextInputTraitsIfNeeded()
            if let root = self.activeWindow()?.rootViewController?.view {
                root.becomeFirstResponder()
            }
        }
    }

    func hideKeyboard() {
        DispatchQueue.main.async {
            UIApplication.shared.sendAction(
                #selector(UIResponder.resignFirstResponder),
                to: nil,
                from: nil,
                for: nil
            )
        }
    }

    func setOrientation(mode: UInt8) {
        DispatchQueue.main.async {
            guard #available(iOS 16.0, *) else { return }
            guard let scene = self.activeWindow()?.windowScene else { return }
            let mask: UIInterfaceOrientationMask
            switch mode {
            case 1: mask = .landscape
            case 2: mask = .portrait
            default: mask = .allButUpsideDown
            }
            scene.requestGeometryUpdate(.iOS(interfaceOrientations: mask)) { _ in }
        }
    }

    func haptic(kind: UInt8) {
        DispatchQueue.main.async {
            switch kind {
            case 0:
                let g = UISelectionFeedbackGenerator()
                g.prepare()
                g.selectionChanged()
            case 1:
                let g = UIImpactFeedbackGenerator(style: .light)
                g.prepare()
                g.impactOccurred()
            case 2:
                let g = UIImpactFeedbackGenerator(style: .heavy)
                g.prepare()
                g.impactOccurred()
            default:
                let g = UINotificationFeedbackGenerator()
                g.prepare()
                g.notificationOccurred(.success)
            }
        }
    }

    func shareText(title: String, text: String) -> Bool {
        DispatchQueue.main.async {
            guard let presenter = self.topViewController() else { return }
            let vc = UIActivityViewController(activityItems: [text], applicationActivities: nil)
            if !title.isEmpty {
                vc.setValue(title, forKey: "subject")
            }
            if let pop = vc.popoverPresentationController {
                pop.sourceView = presenter.view
                pop.sourceRect = CGRect(
                    x: presenter.view.bounds.midX,
                    y: presenter.view.bounds.midY,
                    width: 1,
                    height: 1
                )
            }
            presenter.present(vc, animated: true)
        }
        return true
    }

    func openURL(_ urlStr: String) {
        guard let url = URL(string: urlStr) else { return }
        DispatchQueue.main.async {
            UIApplication.shared.open(url, options: [:], completionHandler: nil)
        }
    }

    func presentAlert(title: String, body: String) {
        DispatchQueue.main.async {
            guard let presenter = self.topViewController() else { return }
            let alert = UIAlertController(title: title, message: body, preferredStyle: .alert)
            alert.addAction(UIAlertAction(title: "OK", style: .default))
            presenter.present(alert, animated: true)
        }
    }

    /// Blocking worker-thread entry point for file/folder pickers and Save dialogs.
    func runFileDialog(mode: UInt8, title: String, defaultName: String, extensionsCsv: String) -> String? {
        if Thread.isMainThread {
            return nil
        }
        let sem = DispatchSemaphore(value: 0)
        var resultPaths: [String] = []

        DispatchQueue.main.async {
            guard let presenter = self.topViewController() else {
                sem.signal()
                return
            }

            if mode == 3 {
                self.presentSaveDialog(
                    on: presenter,
                    title: title.isEmpty ? "Save File" : title,
                    defaultName: defaultName.isEmpty ? "place.rbxl" : defaultName
                ) { chosen in
                    if let chosen { resultPaths = [chosen] }
                    sem.signal()
                }
                return
            }

            let allowMulti = (mode == 1)
            let isFolder = (mode == 2)
            let types: [UTType] = isFolder ? [.folder] : self.contentTypes(from: extensionsCsv)
            let picker = UIDocumentPickerViewController(forOpeningContentTypes: types, asCopy: false)
            picker.allowsMultipleSelection = allowMulti

            let coord = DocumentPickerCoordinator { [weak self] urls in
                guard let self else {
                    sem.signal()
                    return
                }
                resultPaths = urls.map { self.retainScopedURL($0) }
                self.activePickerDelegate = nil
                sem.signal()
            }
            self.activePickerDelegate = coord
            picker.delegate = coord
            presenter.present(picker, animated: true)
        }

        sem.wait()
        return resultPaths.isEmpty ? nil : resultPaths.joined(separator: "\n")
    }

    private func presentSaveDialog(
        on presenter: UIViewController,
        title: String,
        defaultName: String,
        completion: @escaping (String?) -> Void
    ) {
        let alert = UIAlertController(
            title: title,
            message: "Files saved to the Rustudio folder appear in the iOS Files app under On My iPhone/iPad > Rustudio.",
            preferredStyle: .alert
        )
        alert.addTextField { tf in
            tf.text = defaultName
            tf.placeholder = "filename"
            tf.clearButtonMode = .whileEditing
        }

        alert.addAction(UIAlertAction(title: "Save to Rustudio Folder", style: .default) { [weak alert] _ in
            let raw = alert?.textFields?.first?.text?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let safeName = (raw.isEmpty ? defaultName : raw).replacingOccurrences(of: "/", with: "_")
            guard let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first else {
                completion(nil)
                return
            }
            try? FileManager.default.createDirectory(at: docs, withIntermediateDirectories: true)
            completion(docs.appendingPathComponent(safeName).path)
        })

        alert.addAction(UIAlertAction(title: "Choose Folder…", style: .default) { [weak self, weak alert] _ in
            guard let self else {
                completion(nil)
                return
            }
            let raw = alert?.textFields?.first?.text?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let safeName = (raw.isEmpty ? defaultName : raw).replacingOccurrences(of: "/", with: "_")
            let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.folder], asCopy: false)
            let coord = DocumentPickerCoordinator { [weak self] urls in
                guard let self, let dir = urls.first else {
                    completion(nil)
                    return
                }
                let dirPath = self.retainScopedURL(dir)
                self.activePickerDelegate = nil
                completion((dirPath as NSString).appendingPathComponent(safeName))
            }
            self.activePickerDelegate = coord
            picker.delegate = coord
            presenter.present(picker, animated: true)
        })

        alert.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in
            completion(nil)
        })

        presenter.present(alert, animated: true)
    }

    private func contentTypes(from csv: String) -> [UTType] {
        let exts = csv
            .split(separator: ",")
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
            .filter { !$0.isEmpty && $0 != "*" }
        if exts.isEmpty {
            return [.item]
        }
        var out: [UTType] = []
        for ext in exts {
            if let ut = UTType(filenameExtension: ext) {
                if !out.contains(ut) {
                    out.append(ut)
                }
            } else {
                // Unknown custom extensions (e.g. .rbxl/.rsaddon): allow generic data so Files doesn't grey them out.
                if !out.contains(.data) {
                    out.append(.data)
                }
            }
        }
        return out.isEmpty ? [.item] : out
    }
}

private final class DocumentPickerCoordinator: NSObject, UIDocumentPickerDelegate {
    private let completion: ([URL]) -> Void
    private var completed = false

    init(completion: @escaping ([URL]) -> Void) {
        self.completion = completion
    }

    private func finish(_ urls: [URL]) {
        guard !completed else { return }
        completed = true
        completion(urls)
    }

    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
        finish(urls)
    }

    func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
        finish([])
    }
}

private func dupCString(_ s: String?) -> UnsafeMutablePointer<CChar>? {
    guard let s, !s.isEmpty else { return nil }
    return strdup(s)
}

@_cdecl("rustudio_ios_init_bridge")
public func rustudio_ios_init_bridge() {
    RustudioIosBridge.shared.install()
}

@_cdecl("rustudio_ios_free_str")
public func rustudio_ios_free_str(_ ptr: UnsafeMutablePointer<CChar>?) {
    if let ptr {
        free(ptr)
    }
}

@_cdecl("rustudio_ios_safe_insets")
public func rustudio_ios_safe_insets(_ outLtrb: UnsafeMutablePointer<Float>?) {
    guard let outLtrb else { return }
    let (l, t, r, b) = RustudioIosBridge.shared.safeInsets()
    outLtrb[0] = l
    outLtrb[1] = t
    outLtrb[2] = r
    outLtrb[3] = b
}

@_cdecl("rustudio_ios_ime_height")
public func rustudio_ios_ime_height() -> Float {
    RustudioIosBridge.shared.imeHeight()
}

@_cdecl("rustudio_ios_take_input_blurred")
public func rustudio_ios_take_input_blurred() -> Bool {
    RustudioIosBridge.shared.takeInputBlurred()
}

@_cdecl("rustudio_ios_show_keyboard")
public func rustudio_ios_show_keyboard() {
    RustudioIosBridge.shared.showKeyboard()
}

@_cdecl("rustudio_ios_hide_keyboard")
public func rustudio_ios_hide_keyboard() {
    RustudioIosBridge.shared.hideKeyboard()
}

@_cdecl("rustudio_ios_set_orientation")
public func rustudio_ios_set_orientation(_ mode: UInt8) {
    RustudioIosBridge.shared.setOrientation(mode: mode)
}

@_cdecl("rustudio_ios_haptic")
public func rustudio_ios_haptic(_ kind: UInt8) {
    RustudioIosBridge.shared.haptic(kind: kind)
}

@_cdecl("rustudio_ios_clipboard_set")
public func rustudio_ios_clipboard_set(_ text: UnsafePointer<CChar>?) {
    guard let text else { return }
    let s = String(cString: text)
    if Thread.isMainThread {
        UIPasteboard.general.string = s
    } else {
        DispatchQueue.main.async {
            UIPasteboard.general.string = s
        }
    }
}

@_cdecl("rustudio_ios_clipboard_get")
public func rustudio_ios_clipboard_get() -> UnsafeMutablePointer<CChar>? {
    let read: () -> String? = { UIPasteboard.general.string }
    let s = Thread.isMainThread ? read() : DispatchQueue.main.sync(execute: read)
    return dupCString(s)
}

@_cdecl("rustudio_ios_share_text")
public func rustudio_ios_share_text(
    _ title: UnsafePointer<CChar>?,
    _ text: UnsafePointer<CChar>?
) -> Bool {
    let t = title.map { String(cString: $0) } ?? ""
    let b = text.map { String(cString: $0) } ?? ""
    return RustudioIosBridge.shared.shareText(title: t, text: b)
}

@_cdecl("rustudio_ios_open_url")
public func rustudio_ios_open_url(_ url: UnsafePointer<CChar>?) {
    guard let url else { return }
    RustudioIosBridge.shared.openURL(String(cString: url))
}

@_cdecl("rustudio_ios_low_memory")
public func rustudio_ios_low_memory() -> Bool {
    RustudioIosBridge.shared.lowMemory()
}

@_cdecl("rustudio_ios_memory_stats")
public func rustudio_ios_memory_stats(
    _ outFootprintMb: UnsafeMutablePointer<UInt64>?,
    _ outAvailMb: UnsafeMutablePointer<UInt64>?
) {
    var info = task_vm_info_data_t()
    var count = mach_msg_type_number_t(
        MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size
    )
    let kr = withUnsafeMutablePointer(to: &info) { ptr in
        ptr.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { intPtr in
            task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), intPtr, &count)
        }
    }
    let footprintBytes: UInt64 = (kr == KERN_SUCCESS) ? UInt64(info.phys_footprint) : 0
    let availBytes = UInt64(os_proc_available_memory())
    outFootprintMb?.pointee = footprintBytes >> 20
    outAvailMb?.pointee = availBytes >> 20
}

private let cachedMetalDevice: MTLDevice? = MTLCreateSystemDefaultDevice()

@_cdecl("rustudio_ios_memory_breakdown")
public func rustudio_ios_memory_breakdown(
    _ outHeapUsedMb: UnsafeMutablePointer<UInt64>?,
    _ outHeapAllocMb: UnsafeMutablePointer<UInt64>?,
    _ outMetalMb: UnsafeMutablePointer<UInt64>?
) {
    var stats = malloc_statistics_t()
    malloc_zone_statistics(nil, &stats)
    outHeapUsedMb?.pointee = UInt64(stats.size_in_use) >> 20
    outHeapAllocMb?.pointee = UInt64(stats.size_allocated) >> 20
    let metalBytes = UInt64(cachedMetalDevice?.currentAllocatedSize ?? 0)
    outMetalMb?.pointee = metalBytes >> 20
}

@_cdecl("rustudio_ios_take_pending_open_url")
public func rustudio_ios_take_pending_open_url() -> UnsafeMutablePointer<CChar>? {
    dupCString(RustudioIosBridge.shared.takePendingOpenPath())
}

@_cdecl("rustudio_ios_file_dialog")
public func rustudio_ios_file_dialog(
    _ mode: UInt8,
    _ title: UnsafePointer<CChar>?,
    _ defaultName: UnsafePointer<CChar>?,
    _ extensionsCsv: UnsafePointer<CChar>?
) -> UnsafeMutablePointer<CChar>? {
    let t = title.map { String(cString: $0) } ?? ""
    let n = defaultName.map { String(cString: $0) } ?? ""
    let e = extensionsCsv.map { String(cString: $0) } ?? ""
    return dupCString(RustudioIosBridge.shared.runFileDialog(
        mode: mode,
        title: t,
        defaultName: n,
        extensionsCsv: e
    ))
}

@_cdecl("rustudio_ios_alert")
public func rustudio_ios_alert(
    _ title: UnsafePointer<CChar>?,
    _ body: UnsafePointer<CChar>?
) {
    let t = title.map { String(cString: $0) } ?? "Rustudio"
    let b = body.map { String(cString: $0) } ?? ""
    RustudioIosBridge.shared.presentAlert(title: t, body: b)
}

@_cdecl("rustudio_ios_fallback_fonts")
public func rustudio_ios_fallback_fonts() -> UnsafeMutablePointer<CChar>? {
    // Keep only lightweight single-face symbol/script fallbacks on iOS.
    // Loading multi-face CJK `.ttc` collections (PingFang/Hiragino/AppleSDGothicNeo)
    // and SFUI into Rust's leaked font Vec adds ~145 MiB of permanent heap at boot
    // and pushes large places into repeated Jetsam memory warnings.
    let fontNames = [
        "AppleSymbols",
        "STIXGeneral-Regular",
        "GeezaPro",
        "Thonburi",
        "DevanagariSangamMN",
        "KohinoorBangla-Regular",
        "ArialHebrew",
    ]
    let maxSingleBytes: UInt64 = 6 * 1024 * 1024
    let maxTotalBytes: UInt64 = 8 * 1024 * 1024
    var totalBytes: UInt64 = 0
    var found: [String] = []
    let fm = FileManager.default

    func tryAdd(_ path: String) {
        guard !path.isEmpty, !found.contains(path) else { return }
        let ext = URL(fileURLWithPath: path).pathExtension.lowercased()
        guard ext != "ttc" && ext != "otc" else { return }
        guard let attrs = try? fm.attributesOfItem(atPath: path),
              let size = attrs[.size] as? UInt64,
              size > 0,
              size <= maxSingleBytes,
              totalBytes + size <= maxTotalBytes
        else { return }
        totalBytes += size
        found.append(path)
    }

    for name in fontNames {
        let wanted = CTFontDescriptorCreateWithNameAndSize(name as CFString, 12.0)
        guard let matched = CTFontDescriptorCreateMatchingFontDescriptor(wanted, nil),
              let urlObj = CTFontDescriptorCopyAttribute(matched, kCTFontURLAttribute),
              let url = urlObj as? URL
        else {
            continue
        }
        tryAdd(url.path)
    }
    tryAdd("/System/Library/Fonts/Core/AppleSymbols.ttf")
    return found.isEmpty ? nil : dupCString(found.joined(separator: "\n"))
}

@_cdecl("rustudio_ios_is_ipad")
public func rustudio_ios_is_ipad() -> Bool {
    RustudioIosBridge.shared.isIpad()
}
