# Homebrew formula for Morpheus (prebuilt GitHub Release binaries).
#
# Release maintenance:
#   When cutting a new GitHub Release tag (e.g. v0.2.0-beta.4), update `version`
#   below and replace each `REPLACE_WITH_SHA256_*` placeholder with the 64-char
#   hex digest from the matching `morpheus-<target>.tar.gz.sha256` release asset:
#
#     TAG="v0.2.0-beta.4"
#     for target in \
#       aarch64-apple-darwin \
#       x86_64-apple-darwin \
#       aarch64-unknown-linux-gnu \
#       x86_64-unknown-linux-gnu; do
#       printf '%s: ' "$target"
#       curl -fsSL "https://github.com/ARelaxedScholar/morpheus/releases/download/${TAG}/morpheus-${target}.tar.gz.sha256" | awk '{print $1}'
#     done
#
# Local install (once real SHA256s are populated):
#   brew install --formula packaging/homebrew/morpheus.rb

class Morpheus < Formula
  desc "Fast single-binary terminal control plane for AI coding agents"
  homepage "https://getmorpheus.dev"
  version "0.2.0-beta.4"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256_AARCH64_APPLE_DARWIN"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-apple-darwin.tar.gz"
      sha256 "REPLACE_WITH_SHA256_X86_64_APPLE_DARWIN"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_SHA256_AARCH64_UNKNOWN_LINUX_GNU"
    end

    on_intel do
      url "https://github.com/ARelaxedScholar/morpheus/releases/download/v#{version}/morpheus-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "REPLACE_WITH_SHA256_X86_64_UNKNOWN_LINUX_GNU"
    end
  end

  def install
    bin.install "morpheus"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/morpheus --version")
  end
end
