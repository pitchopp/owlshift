# Rendered by scripts/release/homebrew-formula.sh for release 0.3.1.
class Owlshift < Formula
  desc "Coding agents that work your backlog and ask on the ticket"
  homepage "https://github.com/pitchopp/owlshift"
  version "0.3.1"
  license "Apache-2.0"

  depends_on :macos

  on_macos do
    on_arm do
      url "https://github.com/pitchopp/owlshift/releases/download/v0.3.1/owlshift-0.3.1-aarch64-apple-darwin.tar.gz"
      sha256 "2dc139decc8a363f45dffd9978cb8346d36924913695ea17c1d3a4b468f8d202"
    end
    on_intel do
      url "https://github.com/pitchopp/owlshift/releases/download/v0.3.1/owlshift-0.3.1-x86_64-apple-darwin.tar.gz"
      sha256 "99f32992557df48968eb592ad04a6ad5d14476b72e63246e321470f1f44185eb"
    end
  end

  def install
    bin.install "owlshift"
  end

  test do
    assert_match "owlshift #{version}", shell_output("#{bin}/owlshift --version")
  end
end
