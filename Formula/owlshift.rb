# Rendered by scripts/release/homebrew-formula.sh for release 0.3.2.
class Owlshift < Formula
  desc "Coding agents that work your backlog and ask on the ticket"
  homepage "https://github.com/pitchopp/owlshift"
  version "0.3.2"
  license "Apache-2.0"

  depends_on :macos

  on_macos do
    on_arm do
      url "https://github.com/pitchopp/owlshift/releases/download/v0.3.2/owlshift-0.3.2-aarch64-apple-darwin.tar.gz"
      sha256 "72ca5e93c5b04fab5985f71f4e710cd6f7ee4a593f79f5a03137067bed4cc45a"
    end
    on_intel do
      url "https://github.com/pitchopp/owlshift/releases/download/v0.3.2/owlshift-0.3.2-x86_64-apple-darwin.tar.gz"
      sha256 "c67179616ed18489d6e0d227506ce0ad7e575000c572688edb0ce526d6f66f4a"
    end
  end

  def install
    bin.install "owlshift"
  end

  test do
    assert_match "owlshift #{version}", shell_output("#{bin}/owlshift --version")
  end
end
