# Template of the Homebrew formula for revu, which installs the prebuilt binaries.
#
# This is not the formula that `brew install lgbarn/tap/revu` reads. That one is
# `Formula/revu.rb` in lgbarn/homebrew-tap. On each release, the `update-tap` job in
# .github/workflows/release.yml makes it from this file: it sets the version, fills in
# the four checksums, and leaves out these comments. So change the formula here, not in
# the tap. See "Maintaining the tap" in README.md.
#
# The job finds its places by the `version` line and the TODO_FILL_SHA256 names.
class Revu < Formula
  desc "Fast, memory-safe terminal diff/review tool"
  homepage "https://github.com/lgbarn/revu"
  version "0.6.1" # Must match Cargo.toml and the release tag (without leading 'v').
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/lgbarn/revu/releases/download/v#{version}/revu-aarch64-apple-darwin.tar.gz"
      sha256 "TODO_FILL_SHA256_aarch64-apple-darwin"
    end
    on_intel do
      url "https://github.com/lgbarn/revu/releases/download/v#{version}/revu-x86_64-apple-darwin.tar.gz"
      sha256 "TODO_FILL_SHA256_x86_64-apple-darwin"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/lgbarn/revu/releases/download/v#{version}/revu-aarch64-unknown-linux-musl.tar.gz"
      sha256 "TODO_FILL_SHA256_aarch64-unknown-linux-musl"
    end
    on_intel do
      url "https://github.com/lgbarn/revu/releases/download/v#{version}/revu-x86_64-unknown-linux-musl.tar.gz"
      sha256 "TODO_FILL_SHA256_x86_64-unknown-linux-musl"
    end
  end

  def install
    bin.install "revu"
  end

  test do
    assert_match "revu", shell_output("#{bin}/revu --version")
  end
end
