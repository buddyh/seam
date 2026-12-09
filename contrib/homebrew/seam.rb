# Homebrew Cask template for buddyh/homebrew-tap (Casks/seam.rb).
# Before publishing to buddyh/homebrew-tap:
#   1. Copy this file to Casks/seam.rb in buddyh/homebrew-tap.
#   2. Set `version` and `sha256` from the published GitHub release SHA256SUMS
#      (using the signed/notarized Seam-v<version>-macos-arm64.zip built via
#      scripts/release-local.sh).
cask "seam" do
  version "0.1.0"
  sha256 "df0fc5594421e53c45eb58f68ab45ba0647a300a456f99e1df202c1709c4e5b9"

  url "https://github.com/buddyh/seam/releases/download/v#{version}/Seam-v#{version}-macos-arm64.zip"
  name "Seam"
  desc "Share keyboard, mouse, clipboard and audio with a Hyprland Linux machine"
  homepage "https://github.com/buddyh/seam"

  depends_on arch: :arm64
  depends_on macos: :sonoma

  app "Seam.app"
  binary "#{appdir}/Seam.app/Contents/Helpers/seam"

  zap trash: [
    "~/.config/seam",
    "~/Library/Logs/Seam",
    "~/Library/Preferences/dev.seam.Seam.plist",
  ]
end
