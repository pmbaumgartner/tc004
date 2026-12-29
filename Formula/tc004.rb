# Draft: the address and checksum work only after the repository and tag v0.1.0
# are on GitHub. To get the checksum, download the file at `url` and run
# `shasum -a 256` on it.
class Tc004 < Formula
  desc "Show photos from a TOPDON TC004 Mini thermal camera in Finder"
  homepage "https://github.com/pmbaumgartner/tc004"
  url "https://github.com/pmbaumgartner/tc004/archive/refs/tags/v0.1.0.tar.gz"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"
  license "MIT"
  head "https://github.com/pmbaumgartner/tc004.git", branch: "main"

  depends_on "rust" => :build
  depends_on :macos

  def install
    system "cargo", "install", *std_cargo_args
  end

  service do
    run [opt_bin/"tc004", "watch"]
    keep_alive true
    log_path var/"log/tc004.log"
    error_log_path var/"log/tc004.log"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/tc004 --version")
    (testpath/"plain.jpeg").write "not a thermal photo"
    assert_match "had problems", shell_output("#{bin}/tc004 convert plain.jpeg 2>&1", 1)
  end
end
