# Homebrew formula for Morpheus (prebuilt GitHub Release binaries).
#
# Release maintenance:
#   When cutting a new GitHub Release tag (e.g. v0.2.0-beta.6), update `version`
#   below and replace each SHA-256 digest with the 64-char hex digest from the
#   matching `morpheus-<target>.tar.gz.sha256` release asset:
#
#     TAG="v0.2.0-beta.6"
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
  version "0.2.0-beta.6"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-apple-darwin.tar.gz"
      sha256 "b852637cb2bd1706278d3c40d465211a9959a4f645d748b862bba2bb16fe49b9"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-apple-darwin.tar.gz"
      sha256 "289841e12de8d7012f23217c4d1957329f8e1f1b3c164d2ba85c1af864503100"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "74ed17a28d6049df190035cdb8e4ebe3df5e057566286e86feb49e09acfac5ca"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "9af17efd322e542d5b3cb48f768be23c3ac21ae831fd958b43100386ed24f883"
    end
  end

  def install
    bin.install "morpheus"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/morpheus --version")
  end
end
