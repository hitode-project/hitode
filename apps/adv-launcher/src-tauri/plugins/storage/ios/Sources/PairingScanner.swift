#sourceLocation(file: "tauri-plugin-storage/PairingScanner.swift", line: 2)
import AVFoundation
import UIKit

final class PairingScanner: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
  var camera: AVCaptureDevice!
  var completion: ((String, String?) -> Void)?
  private let session = AVCaptureSession()
  private let capture = DispatchQueue(label: "org.hitode.pairing.camera")
  private lazy var preview = AVCaptureVideoPreviewLayer(session: session)
  private let guide = UIView()
  private let prompt = UILabel()
  private let torch = UIButton(type: .system)

  private func label(_ en: String, _ zh: String, _ ja: String) -> String {
    switch Locale.preferredLanguages.first?.prefix(2) {
    case "zh": return zh
    case "ja": return ja
    default: return en
    }
  }

  override func viewDidLoad() {
    super.viewDidLoad()
    view.backgroundColor = .black
    preview.videoGravity = .resizeAspectFill
    view.layer.addSublayer(preview)
    guide.layer.borderWidth = 3
    guide.layer.borderColor = UIColor.white.cgColor
    guide.layer.cornerRadius = 18
    guide.isUserInteractionEnabled = false
    view.addSubview(guide)

    prompt.text = label("Frame the pairing QR code", "将配对二维码放入框内", "ペアリング用のQRコードを枠に合わせてください")
    prompt.textAlignment = .center
    prompt.numberOfLines = 0
    prompt.font = .preferredFont(forTextStyle: .headline)
    prompt.adjustsFontForContentSizeCategory = true
    prompt.textColor = .white
    prompt.backgroundColor = UIColor.black.withAlphaComponent(0.65)
    prompt.translatesAutoresizingMaskIntoConstraints = false
    view.addSubview(prompt)

    let cancel = UIButton(type: .system)
    cancel.setTitle(label("Cancel", "取消", "キャンセル"), for: .normal)
    cancel.addTarget(self, action: #selector(cancelScan), for: .touchUpInside)
    torch.setTitle(label("Flash on", "打开手电筒", "ライトを点ける"), for: .normal)
    torch.setTitle(label("Flash off", "关闭手电筒", "ライトを消す"), for: .selected)
    torch.addTarget(self, action: #selector(toggleTorch), for: .touchUpInside)
    let controls = UIStackView()
    controls.spacing = 16
    for button in camera.hasTorch ? [cancel, torch] : [cancel] {
      button.tintColor = .white
      button.backgroundColor = UIColor.black.withAlphaComponent(0.7)
      button.layer.cornerRadius = 12
      button.widthAnchor.constraint(greaterThanOrEqualToConstant: 104).isActive = true
      controls.addArrangedSubview(button)
    }
    controls.translatesAutoresizingMaskIntoConstraints = false
    view.addSubview(controls)
    let safe = view.safeAreaLayoutGuide
    NSLayoutConstraint.activate([
      prompt.topAnchor.constraint(equalTo: safe.topAnchor, constant: 12),
      prompt.leadingAnchor.constraint(equalTo: safe.leadingAnchor),
      prompt.trailingAnchor.constraint(equalTo: safe.trailingAnchor),
      prompt.heightAnchor.constraint(greaterThanOrEqualToConstant: 52),
      controls.bottomAnchor.constraint(equalTo: safe.bottomAnchor, constant: -16),
      controls.centerXAnchor.constraint(equalTo: safe.centerXAnchor),
      controls.heightAnchor.constraint(equalToConstant: 52),
    ])
  }

  override func viewDidLayoutSubviews() {
    super.viewDidLayoutSubviews()
    preview.frame = view.bounds
    let size = min(view.bounds.width, view.bounds.height) * 0.72
    guide.bounds = CGRect(x: 0, y: 0, width: size, height: size)
    guide.center = CGPoint(x: view.bounds.midX, y: view.bounds.midY)
    guard let orientation = view.window?.windowScene?.interfaceOrientation,
          let connection = preview.connection, connection.isVideoOrientationSupported else { return }
    switch orientation {
    case .landscapeLeft: connection.videoOrientation = .landscapeLeft
    case .landscapeRight: connection.videoOrientation = .landscapeRight
    case .portraitUpsideDown: connection.videoOrientation = .portraitUpsideDown
    default: connection.videoOrientation = .portrait
    }
  }

  override func viewDidAppear(_ animated: Bool) {
    super.viewDidAppear(animated)
    guard completion != nil else { return }
    capture.async { [self] in
      let output = AVCaptureMetadataOutput()
      guard let input = try? AVCaptureDeviceInput(device: camera), session.canAddInput(input) else {
        return unavailable()
      }
      session.addInput(input)
      guard session.canAddOutput(output) else { return unavailable() }
      session.addOutput(output)
      guard output.availableMetadataObjectTypes.contains(.qr) else { return unavailable() }
      output.setMetadataObjectsDelegate(self, queue: .main)
      output.metadataObjectTypes = [.qr]
      session.startRunning()
      if !session.isRunning { return unavailable() }
      DispatchQueue.main.async { self.view.setNeedsLayout() }
    }
  }

  private func unavailable() {
    DispatchQueue.main.async { self.finish("unavailable") }
  }

  override func viewDidDisappear(_ animated: Bool) {
    super.viewDidDisappear(animated)
    finish("cancelled", dismissView: false)
  }

  @objc private func cancelScan() { finish("cancelled") }

  @objc private func toggleTorch() {
    let enabled = !torch.isSelected
    torch.isSelected = enabled
    capture.async { [self] in
      do {
        try camera.lockForConfiguration()
        defer { camera.unlockForConfiguration() }
        camera.torchMode = enabled ? .on : .off
      } catch {
        DispatchQueue.main.async { self.torch.isEnabled = false }
      }
    }
  }

  private func finish(_ status: String, uri: String? = nil, dismissView: Bool = true) {
    guard let resolve = completion else { return }
    completion = nil
    capture.async { [session] in session.stopRunning() }
    if uri != nil { UINotificationFeedbackGenerator().notificationOccurred(.success) }
    if dismissView {
      dismiss(animated: true) { resolve(status, uri) }
    } else {
      resolve(status, uri)
    }
  }

  private func valid(_ uri: String) -> Bool {
    let prefix = "hitode-pair://v2?"
    guard uri.hasPrefix(prefix), uri.utf8.count <= 512,
          uri.utf8.allSatisfy({ (33...126).contains($0) }) else { return false }
    let parts = uri.dropFirst(prefix.count).split(separator: "&", omittingEmptySubsequences: false)
    var fields = [String: String]()
    for part in parts {
      let pair = part.split(separator: "=", maxSplits: 1)
      guard pair.count == 2 else { return false }
      fields[String(pair[0])] = String(pair[1])
    }
    guard parts.count == 4, let port = fields["p"], port.allSatisfy({ $0.isNumber }),
          let number = UInt16(port), number > 0 else { return false }
    func matches(_ key: String, _ pattern: String) -> Bool {
      fields[key]?.range(of: pattern, options: .regularExpression) != nil
    }
    return matches("h", #"^[a-zA-Z0-9.:\[\]-]+$"#)
      && matches("k", #"^[0-9a-tA-Tv-zV-Z]{4}-?[0-9a-tA-Tv-zV-Z]{4}$"#)
      && matches("fp", "^[a-fA-F0-9]{32}$")
  }

  func metadataOutput(_ output: AVCaptureMetadataOutput, didOutput objects: [AVMetadataObject],
                      from connection: AVCaptureConnection) {
    guard completion != nil else { return }
    for case let code as AVMetadataMachineReadableCodeObject in objects {
      guard let uri = code.stringValue else { continue }
      if valid(uri) { return finish("scanned", uri: uri) }
      prompt.text = label("Scan a Hitode pairing QR code", "请扫描 Hitode 配对二维码",
                          "Hitodeのペアリング用QRコードを読み取ってください")
    }
  }
}
