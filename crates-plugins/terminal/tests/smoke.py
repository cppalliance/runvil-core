"""Exercise the installed library with a real, explicitly supplied Runvil CLI."""

import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def main():
    runner, build = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
    windows = sys.platform == "win32"
    extension = "dylib" if sys.platform == "darwin" else "so"
    plugin = build / ("plugin_terminal.dll" if windows else f"libplugin_terminal.{extension}")
    helper = build / ("terminal-sandbox.exe" if windows else "terminal-sandbox")
    examples = Path(__file__).resolve().parents[1] / "examples"
    flags = ["--no-default-plugins", "--plugin", str(plugin)]

    with tempfile.TemporaryDirectory() as directory:
        def invoke(action, *args, launcher=helper):
            result = subprocess.run(
                [runner, action, *flags, *args],
                cwd=directory,
                env={**os.environ, "RUNVIL_TERMINAL_HELPER": str(launcher),
                     "RUNVIL_TERMINAL_ROOT": str(examples)},
                timeout=35, capture_output=True, text=True, encoding="utf8", errors="replace",
                check=False,
            )
            if result.returncode:
                raise RuntimeError(result.stderr + result.stdout)
            return result.stdout

        help_text = invoke("doc", "terminal")
        for title in ("exec_command", "write_stdin", "terminal/shell"):
            assert title in help_text, title
        snippets = re.findall(r"```lua\n(.*?)\n```", help_text, re.S)
        assert len(snippets) == 2
        for i, code in enumerate(snippets):
            prompt = Path(directory) / "example.md"
            prompt.write_text(
                "---\nrunvil: 0\nname: example\ndescription: Terminal help\n"
                f"uses: [terminal]\n---\n\n## Run\n\n```lua\n{code}\n```\n",
                encoding="utf8",
            )
            journal = f"help-{i}.db"
            options = ["--offline", "--timeout", "20", "--journal", journal]
            live = invoke("run", *options, prompt)
            print(live.strip(), flush=True)
            replay = invoke("replay", *options, "1", launcher="unavailable")
            assert live == replay, (live, replay)

        for name in ("command.md", "workspace.md"):
            print(invoke("run", "--offline", examples / name).strip())


if __name__ == "__main__":
    main()
