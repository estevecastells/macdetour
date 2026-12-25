// Shell and AppleScript quoting for privileged service updates.

import Foundation

public enum AdminScript {
    /// Wrap a string in single quotes for POSIX `/bin/sh` and `/bin/bash`.
    public static func shellQuote(_ s: String) -> String {
        "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    /// Encode a string as a double-quoted AppleScript string literal.
    ///
    /// Backslashes must be escaped before quotes so `\"` cannot break out of
    /// the string literal and `\'` produced by `shellQuote` never causes a
    /// `-2741` AppleScript syntax error.
    public static func appleScriptStringLiteral(_ s: String) -> String {
        let escaped = s
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
            .replacingOccurrences(of: "\r", with: "\\r")
            .replacingOccurrences(of: "\n", with: "\\n")
            .replacingOccurrences(of: "\t", with: "\\t")
        return "\"\(escaped)\""
    }

    /// Shell command that upgrades the bundled daemon while preserving config and keys.
    public static func upgradeCommand(scriptPath: String, binDir: String) -> String {
        "/bin/bash \(shellQuote(scriptPath)) --upgrade --bin-dir \(shellQuote(binDir))"
    }

    /// AppleScript source running `command` via `do shell script`.
    public static func doShellScript(_ command: String, administratorPrivileges: Bool = true) -> String {
        let suffix = administratorPrivileges ? " with administrator privileges" : ""
        return "do shell script \(appleScriptStringLiteral(command))\(suffix)"
    }
}
