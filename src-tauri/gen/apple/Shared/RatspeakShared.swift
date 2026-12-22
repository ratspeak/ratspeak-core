import Foundation

/// The host's phases, as `ratspeak_host_ios_state` reports them (Android's codes).
enum HostPhase: Int {
    case starting = 0
    case serving = 1
    case failed = 2
    case stopped = 3
}

/// Where Ratspeak Core's app and its packet tunnel meet: the App Group each bundle names in its
/// Info.plist (`RatspeakAppGroup`, from the project's one identifier setting), the host's data root and
/// socket in it, and the host state the tunnel publishes for the app.
enum RatspeakShared {
    static let group = Bundle.main.object(forInfoDictionaryKey: "RatspeakAppGroup") as? String

    static var container: URL? {
        group.flatMap { FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: $0) }
    }

    static var library: URL? { container?.appendingPathComponent("Library", isDirectory: true) }

    /// The host's profile.
    static var dataRoot: URL? { library?.appendingPathComponent("Ratspeak", isDirectory: true) }

    /// Outside the data root, so the path fits `sockaddr_un` (104 bytes with its NUL).
    static var socketPath: String? { container?.appendingPathComponent("h.sock").path }

    private static var hostStateURL: URL? { library?.appendingPathComponent("host-state.json") }

    /// The stop failure when another VPN took the slot (`ratspeak_shell::ios_group`).
    static let superseded = "superseded"

    private static var userStopURL: URL? { library?.appendingPathComponent("user-stopped") }

    /// Who turned the VPN off: Ratspeak Core's Turn off, or the Settings switch.
    enum Stopper: String {
        case app
        case settings
    }

    /// The person turned the VPN off, so opening Ratspeak Core leaves it off. Core's Turn off holds
    /// until a Start; a stop iOS reports as the user's (the Settings switch, maybe a shutdown) holds
    /// only in the boot it was made in, so opening Core after a reboot brings the network back.
    static var userStopHolds: Bool {
        guard let url = userStopURL, let data = try? Data(contentsOf: url),
              let record = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return false }
        if record["by"] as? String == Stopper.app.rawValue { return true }
        guard let written = record["boot"] as? Int, let now = bootTime else { return false }
        return abs(written - now) <= bootSlack
    }

    /// A stop by `by`; Core's own Turn off is never narrowed to the Settings rule.
    static func noteUserStop(by: Stopper) {
        guard let url = userStopURL else { return }
        if by == .settings, userStopHolds,
           let data = try? Data(contentsOf: url),
           (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["by"] as? String
            == Stopper.app.rawValue
        {
            return
        }
        var record: [String: Any] = ["by": by.rawValue]
        if let boot = bootTime { record["boot"] = boot }
        guard let data = try? JSONSerialization.data(withJSONObject: record) else { return }
        try? FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try? data.write(to: url, options: .atomic)
    }

    static func clearUserStop() {
        guard let url = userStopURL else { return }
        try? FileManager.default.removeItem(at: url)
    }

    /// How far `kern.boottime` may move within one boot as the clock is set (`ratspeak_shell::ios_group`).
    private static let bootSlack = 30

    /// When this boot began (Unix seconds).
    static var bootTime: Int? {
        var mib: [Int32] = [CTL_KERN, KERN_BOOTTIME]
        var boot = timeval()
        var size = MemoryLayout<timeval>.size
        guard sysctl(&mib, 2, &boot, &size, nil, 0) == 0, boot.tv_sec > 0 else { return nil }
        return Int(boot.tv_sec)
    }

    /// Written by the tunnel on every change, so the app can say why no host serves while none runs,
    /// with its `build` (version, newest schema, API) for Ratspeak's check before it moves its data. It
    /// is this iPhone's alone: a phone set up from a backup has none until its tunnel runs. Without a
    /// `build` (the app knows none) the record keeps the one published last.
    static func publishHost(_ phase: HostPhase, failure: String?, build: [String: Any]? = nil) {
        guard var url = hostStateURL else { return }
        var record = build ?? lastBuild(at: url)
        record["state"] = phase.rawValue
        record["pid"] = Int(getpid())
        // Ratspeak reads a starting or serving record from an earlier boot as off.
        if let boot = bootTime { record["boot"] = boot }
        if let failure { record["failure"] = failure }
        guard let data = try? JSONSerialization.data(withJSONObject: record) else { return }
        try? FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try? data.write(to: url, options: .atomic)
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? url.setResourceValues(values)
    }

    private static func lastBuild(at url: URL) -> [String: Any] {
        guard let data = try? Data(contentsOf: url),
              let record = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return [:] }
        return record.filter { buildKeys.contains($0.key) }
    }

    private static let buildKeys: Set<String> = ["version", "schema_max", "api", "encrypted"]

    static func publishedHost() -> (phase: HostPhase, failure: String?)? {
        guard let url = hostStateURL, let data = try? Data(contentsOf: url),
              let record = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let phase = (record["state"] as? Int).flatMap(HostPhase.init(rawValue:))
        else { return nil }
        return (phase, record["failure"] as? String)
    }
}
