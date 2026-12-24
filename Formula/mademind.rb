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
      url "https://github.com/axxapy/mademind/releases/download/v0.3.0/mademind-0.3.0-macos-arm64.tar.gz"
      sha256 "4bc2697aa98d5f37d9c8d05f78052fa236feb175c1b3b88b9a810f4b80733e81"
    end
    on_intel do
      url "https://github.com/axxapy/mademind/releases/download/v0.3.0/mademind-0.3.0-macos-x86_64.tar.gz"
      sha256 "a3ecd2ded412d90a121ae52df8ba313825cca7d1355f52b5bf2c1c91ca8de2dd"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/axxapy/mademind/releases/download/v0.3.0/mademind-0.3.0-linux-arm64-musl.tar.gz"
      sha256 "8c064fa01d23106db5dbbb032286bea5d6b1b52cb134d3ab47ebb66a843df032"
    end
    on_intel do
      url "https://github.com/axxapy/mademind/releases/download/v0.3.0/mademind-0.3.0-linux-x86_64-musl.tar.gz"
      sha256 "c73307a5e1ff3caab080a394c83442fdae8b0fe3ad2700a4e65a5b3b133a9cb6"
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
