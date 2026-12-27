# Homebrew formula for Morpheus (prebuilt GitHub Release binaries).
#
# Release maintenance:
#   When cutting a new GitHub Release tag (e.g. v0.2.0-beta.7), update `version`
#   below and replace each SHA-256 digest with the 64-char hex digest from the
#   matching `morpheus-<target>.tar.gz.sha256` release asset:
#
#     TAG="v0.2.0-beta.7"
#     for target in \
#       aarch64-apple-darwin \
#       x86_64-apple-darwin \
#       aarch64-unknown-linux-gnu \
#       x86_64-unknown-linux-gnu; do
#       printf '%s: ' "$target"
#       curl -fsSL "https://github.com/ARelaxedScholar/morpheus/releases/download/${TAG}/morpheus-${target}.tar.gz.sha256" | awk '{print $1}'
#     done
#
# Install via tap:
#   brew install ARelaxedScholar/tap/morpheus

class Morpheus < Formula
  desc "Fast single-binary terminal control plane for AI coding agents"
  homepage "https://getmorpheus.dev"
  version "0.2.0-beta.7"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-apple-darwin.tar.gz"
      sha256 "15b2e11985cf92cf175f4f716d210f3a7ad5195ffe07a3d88505b260bac3af4a"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-apple-darwin.tar.gz"
      sha256 "435fc554299130574fc9d2578bd17c737fb87cd12efb951b7bf01ce05f3c23d0"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "6ee0f78dc771999d350cd6dc419a27c6fe7fb9b21bf7cce55d559a410c032b61"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "59cf0c064de96bd1aa787f7b3268f8c7a0d515eb91044a479d7168ab2c912340"
    end
  end

  def install
    bin.install "morpheus"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/morpheus --version")
  end
end
