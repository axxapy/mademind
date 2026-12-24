# Homebrew formula: prebuilt release binaries (macOS: Metal; Linux: static
# musl, CPU). This repo is its own tap:
#
#   brew tap axxapy/mademind https://github.com/axxapy/mademind
#   brew install axxapy/mademind/mademind
#   brew services start mademind      # serves ~/.config/mademind/config.toml
#
# Bumped by the release workflow (formula job) after each release; by hand:
# scripts/bump-formula.sh <version> (URLs + sha256 from SHA256SUMS).
class Mademind < Formula
  desc "Your notes, searchable by your AI agents (qmd-compatible search server)"
  homepage "https://github.com/axxapy/mademind"
  license "AGPL-3.0-only"

  on_macos do
    on_arm do
      url "https://github.com/axxapy/mademind/releases/download/v0.2.2/mademind-0.2.2-macos-arm64.tar.gz"
      sha256 "9b4c1efbb2e81ca7e759d8b844f052bc3fa8298ec8cb2dfa6eb9139d680e511b"
    end
    on_intel do
      url "https://github.com/axxapy/mademind/releases/download/v0.2.2/mademind-0.2.2-macos-x86_64.tar.gz"
      sha256 "aa854341292e63affadaec4cb447939cba91c0b838fb749f6d1e222ef1b3bd52"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/axxapy/mademind/releases/download/v0.2.2/mademind-0.2.2-linux-arm64-musl.tar.gz"
      sha256 "1fdc0310cd14799fc272b7d000138ca7be2953222c15f0992c68d49d18f28535"
    end
    on_intel do
      url "https://github.com/axxapy/mademind/releases/download/v0.2.2/mademind-0.2.2-linux-x86_64-musl.tar.gz"
      sha256 "a9ac35a554ede88ba7f1ad3a8438585f2122fdf07b1f5f823e5ba98ab14901e7"
    end
  end

  # --HEAD builds from source (llama.cpp: cmake + a C++ toolchain).
  head do
    url "https://github.com/axxapy/mademind.git", branch: "master"
    depends_on "cmake" => :build
    depends_on "rust" => :build
  end

  def install
    # not in the archives up to 0.2.2
    prefix.install "THIRD-PARTY-LICENSES" if File.exist?("THIRD-PARTY-LICENSES")
    if build.head?
      system "cargo", "install", *std_cargo_args
      pkgshare.install "clients", "config.example.toml", "config.reference.toml"
      return
    end

    bin.install "mademind"
    # Clients (MCP stdio proxy, pi extension, auth CLI) at a path that
    # survives upgrades: #{HOMEBREW_PREFIX}/opt/mademind/share/mademind/clients
    pkgshare.install "clients", "config.example.toml", "config.reference.toml"
  end

  def caveats
    <<~EOS
      The service reads ~/.config/mademind/config.toml; start from
        #{opt_pkgshare}/config.example.toml
      Index and models go to ~/.cache/mademind (models: ~2 GB on first use).
      Clients (MCP stdio proxy, pi extension): #{opt_pkgshare}/clients
    EOS
  end

  service do
    run [opt_bin/"mademind", "serve", "-c", "#{Dir.home}/.config/mademind/config.toml"]
    keep_alive true
    log_path var/"log/mademind.log"
    error_log_path var/"log/mademind.log"
  end

  test do
    assert_match "mademind #{version}", shell_output("#{bin}/mademind --version")
  end
end
