# Homebrew formula for Morpheus (prebuilt GitHub Release binaries).
#
# Release maintenance:
#   When cutting a new GitHub Release tag (e.g. v0.2.0-beta.5), update `version`
#   below and replace each SHA-256 digest with the 64-char hex digest from the
#   matching `morpheus-<target>.tar.gz.sha256` release asset:
#
#     TAG="v0.2.0-beta.5"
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
  version "0.2.0-beta.5"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-apple-darwin.tar.gz"
      sha256 "7b3a9f037d18651badcb471aed5ea869f769fbf6345a5f97c0608427e009774d"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-apple-darwin.tar.gz"
      sha256 "4e16896376f2cac391f2202126907a342b478598b5e91c4151547621f54b18c5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "42ffaa38ff72dcf0d5625fa03af0eda5c676220ff672f38dfeb9dcd36031fbac"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "0367e093ece106084ed28c89eaaf95a0ea9c5e234a13672d7303cbb826dd44ee"
    end
  end

  def install
    bin.install "morpheus"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/morpheus --version")
  end
end
