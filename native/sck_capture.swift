import AVFoundation
import CoreGraphics
import CoreImage
import CoreMedia
import Foundation
import ScreenCaptureKit

private struct SessionOptions {
    let displayIndex: Int
    let x: Int
    let y: Int
    let width: Int
    let height: Int
    let outputWidth: Int
    let outputHeight: Int
    let fps: Int
    let quality: Int
}

private func logError(_ message: String) {
    if let data = ("sck_capture: \(message)\n").data(using: .utf8) {
        FileHandle.standardError.write(data)
    }
}

@available(macOS 13.0, *)
private final class CaptureSession: NSObject, SCStreamOutput {
    private let options: SessionOptions
    private let quality: CGFloat
    private let ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let lock = NSCondition()
    private var latestFrame: Data?
    private var latestSequence: UInt64 = 0
    private var deliveredSequence: UInt64 = 0
    private var stream: SCStream?
    private let outputQueue = DispatchQueue(label: "screensaurus.sck.output", qos: .userInteractive)

    init(options: SessionOptions) {
        self.options = options
        self.quality = CGFloat(max(1, min(100, options.quality))) / 100.0
        super.init()
    }

    func start() async throws {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard options.displayIndex >= 0, options.displayIndex < content.displays.count else {
            throw NSError(domain: "screensaurus.sck", code: -10, userInfo: [NSLocalizedDescriptionKey: "display index out of range"])
        }

        let display = content.displays[options.displayIndex]
        let filter = SCContentFilter(display: display, excludingWindows: [])

        let config = SCStreamConfiguration()
        config.minimumFrameInterval = CMTime(value: 1, timescale: Int32(max(1, options.fps)))
        config.queueDepth = 2
        config.showsCursor = true
        config.pixelFormat = kCVPixelFormatType_32BGRA
        config.width = options.outputWidth
        config.height = options.outputHeight
        config.sourceRect = CGRect(x: options.x, y: options.y, width: options.width, height: options.height)

        let stream = SCStream(filter: filter, configuration: config, delegate: nil)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: outputQueue)
        try await stream.startCapture()
        self.stream = stream
    }

    func stop() async {
        if let stream {
            do {
                try await stream.stopCapture()
            } catch {
                logError("stopCapture failed: \(error)")
            }
        }

        signalWaiters()
    }

    private func signalWaiters() {
        lock.lock()
        lock.broadcast()
        lock.unlock()
    }

    func nextFrame(timeoutMs: Int32) -> Data? {
        let timeoutDate = Date(timeIntervalSinceNow: Double(max(0, timeoutMs)) / 1000.0)

        lock.lock()
        defer { lock.unlock() }

        while latestFrame == nil {
            if !lock.wait(until: timeoutDate) {
                return nil
            }
        }

        while latestSequence <= deliveredSequence {
            if !lock.wait(until: timeoutDate) {
                // No new frame arrived in time. Return latest known frame so the client loop doesn't stall.
                return latestFrame
            }
        }

        deliveredSequence = latestSequence
        return latestFrame
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of outputType: SCStreamOutputType) {
        guard outputType == .screen else {
            return
        }
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            return
        }

        let image = CIImage(cvPixelBuffer: pixelBuffer)
        let colorSpace = CGColorSpaceCreateDeviceRGB()

        guard let jpegData = ciContext.jpegRepresentation(
            of: image,
            colorSpace: colorSpace,
            options: [kCGImageDestinationLossyCompressionQuality as CIImageRepresentationOption: quality]
        ) else {
            return
        }

        lock.lock()
        latestFrame = jpegData
        latestSequence &+= 1
        lock.broadcast()
        lock.unlock()
    }
}

@available(macOS 13.0, *)
private final class SessionRegistry {
    static let shared = SessionRegistry()

    private let lock = NSLock()
    private var nextSessionId: Int64 = 1
    private var sessions: [Int64: CaptureSession] = [:]

    func insert(_ session: CaptureSession) -> Int64 {
        lock.lock()
        defer { lock.unlock() }

        let sessionId = nextSessionId
        nextSessionId &+= 1
        sessions[sessionId] = session
        return sessionId
    }

    func get(_ sessionId: Int64) -> CaptureSession? {
        lock.lock()
        defer { lock.unlock() }
        return sessions[sessionId]
    }

    func remove(_ sessionId: Int64) -> CaptureSession? {
        lock.lock()
        defer { lock.unlock() }
        return sessions.removeValue(forKey: sessionId)
    }
}

@_cdecl("sck_start_session")
public func sck_start_session(
    _ displayIndex: Int32,
    _ x: Int32,
    _ y: Int32,
    _ width: Int32,
    _ height: Int32,
    _ outWidth: Int32,
    _ outHeight: Int32,
    _ fps: Int32,
    _ quality: Int32
) -> Int64 {
    guard #available(macOS 13.0, *) else {
        logError("ScreenCaptureKit requires macOS 13+")
        return -1
    }

    if width <= 0 || height <= 0 || outWidth <= 0 || outHeight <= 0 {
        logError("invalid dimensions")
        return -2
    }

    let options = SessionOptions(
        displayIndex: Int(displayIndex),
        x: Int(x),
        y: Int(y),
        width: Int(width),
        height: Int(height),
        outputWidth: Int(outWidth),
        outputHeight: Int(outHeight),
        fps: Int(max(1, fps)),
        quality: Int(max(1, min(100, quality)))
    )

    let session = CaptureSession(options: options)
    let semaphore = DispatchSemaphore(value: 0)
    var startError: Error?

    Task {
        do {
            try await session.start()
        } catch {
            startError = error
        }
        semaphore.signal()
    }

    semaphore.wait()

    if let startError {
        logError("start session failed: \(startError)")
        return -3
    }

    return SessionRegistry.shared.insert(session)
}

@_cdecl("sck_next_frame")
public func sck_next_frame(
    _ sessionId: Int64,
    _ timeoutMs: Int32,
    _ outPtr: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?,
    _ outLen: UnsafeMutablePointer<Int32>?
) -> Int32 {
    guard #available(macOS 13.0, *) else {
        return -1
    }

    guard let outPtr, let outLen else {
        return -2
    }

    outPtr.pointee = nil
    outLen.pointee = 0

    guard let session = SessionRegistry.shared.get(sessionId) else {
        return -3
    }

    guard let frame = session.nextFrame(timeoutMs: timeoutMs) else {
        return 0
    }

    if frame.count > Int(Int32.max) {
        return -4
    }

    let length = frame.count
    let pointer = UnsafeMutablePointer<UInt8>.allocate(capacity: length)
    frame.copyBytes(to: pointer, count: length)
    outPtr.pointee = pointer
    outLen.pointee = Int32(length)

    return 1
}

@_cdecl("sck_stop_session")
public func sck_stop_session(_ sessionId: Int64) -> Int32 {
    guard #available(macOS 13.0, *) else {
        return 0
    }

    guard let session = SessionRegistry.shared.remove(sessionId) else {
        return 0
    }

    let semaphore = DispatchSemaphore(value: 0)
    Task {
        await session.stop()
        semaphore.signal()
    }
    semaphore.wait()

    return 1
}

@_cdecl("sck_free_frame")
public func sck_free_frame(_ ptr: UnsafeMutablePointer<UInt8>?, _ len: Int32) {
    guard let ptr else {
        return
    }

    ptr.deallocate()
    _ = len
}
