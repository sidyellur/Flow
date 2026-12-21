class FlowVcs < Formula
  desc "Version control for people and AI agents working together"
  homepage "https://github.com/sidyellur/Flow"
  version "0.5.1"
  license "MIT"

  on_macos do
    url "https://github.com/sidyellur/Flow/releases/download/v#{version}/flow-cli-#{version}-macos-arm64.tar.gz"
    sha256 "64c1fff7bbc83138445ed079ee2d5cffcefb02444d419587eb11dcc3a3752cbb"

    depends_on arch: :arm64
  end

  on_linux do
    url "https://github.com/sidyellur/Flow/releases/download/v#{version}/flow-cli-#{version}-linux-x86_64.tar.gz"
    sha256 "faae06212102900a81157c5ecdc759686c6cad13cc49207f032d8f2a2454fd15"

    depends_on arch: :x86_64
  end

  def install
    libexec.install "bin/flow"
    bin.install_symlink libexec/"flow" => "flow-vcs"
  end

  def caveats
    <<~EOS
      Run flow-vcs for version control. Existing flow commands stay unchanged.
      For the short name, use #{opt_libexec}/flow.
      Work on a case-sensitive volume. On macOS, choose APFS (Case-sensitive).
    EOS
  end

  test do
    assert_equal "flow #{version}", shell_output("#{bin}/flow-vcs --version").strip
    (testpath/"sample.txt").write("hello\n")
    if (testpath/"SAMPLE.TXT").exist?
      assert_match "case-sensitive", shell_output("#{bin}/flow-vcs init 2>&1", 1)
      refute_path_exists testpath/".flow"
    else
      system bin/"flow-vcs", "init"
      system bin/"flow-vcs", "save", "First draft"
      system bin/"flow-vcs", "submit"
      assert_match "First draft", shell_output("#{bin}/flow-vcs history")
      system bin/"flow-vcs", "doctor"
    end
  end
end
