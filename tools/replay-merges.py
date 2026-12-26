"""Replay shared file edits from local Git history, without checking out or running its code."""

from collections import Counter
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def history(repo, rev, count):
    def git(*args):
        return subprocess.check_output(["git", "-C", repo, *args])

    def changed(base, tip):
        return set(git("diff", "--no-renames", "--diff-filter=M", "--name-only", "-z",
                       base, tip).split(b"\0")) - {b""}

    merges = git("rev-list", "--first-parent", "--min-parents=2", "--max-parents=2",
                 "--max-count=" + count, "--parents", rev)
    for row in merges.splitlines():
        merge, left, right = row.split()
        ancestor = subprocess.run(["git", "-C", repo, "merge-base", "--all", left, right],
                                  capture_output=True)
        if ancestor.returncode == 1:
            continue
        ancestor.check_returncode()
        if len(ancestor.stdout.splitlines()) != 1:
            continue
        base = ancestor.stdout.strip()
        for path in sorted(changed(base, left) & changed(base, right)):
            if not git("ls-tree", "-z", merge, "--", b":(literal)" + path).startswith(b"100"):
                continue
            blobs = [git("cat-file", "blob", ref + b":" + path)
                     for ref in (base, left, right, merge)]
            if len(set(blobs[:3])) != 3 or any(
                len(b) > 524288 or b"\0" in b for b in blobs
            ):
                continue
            try:
                for blob in blobs:
                    blob.decode()
            except UnicodeDecodeError:
                continue
            yield merge.decode(), os.fsdecode(path), blobs


def reference(inputs):
    with tempfile.TemporaryDirectory() as root:
        paths = [Path(root) / str(i) for i in (1, 0, 2)]
        for path in paths:
            path.write_bytes(inputs[int(path.name)])
        run = subprocess.run(["git", "merge-file", "-p", *paths], capture_output=True)
        if not 0 <= run.returncode <= 127:
            run.check_returncode()
        return run.stdout if run.returncode == 0 else None


def replay(cli, files, order):
    with tempfile.TemporaryDirectory() as root:
        cfg = Path(root) / "config"
        cfg.mkdir()
        (cfg / "config.toml").write_text('user = "replay"\n')
        repo = Path(root) / "repo"
        repo.mkdir()

        def run(*args):
            return subprocess.check_output([cli, *args], cwd=repo,
                                           env=dict(os.environ, ORIGIN_CONFIG_DIR=str(cfg)))

        def install(i):
            for name, (_, _, inputs) in files.items():
                (repo / name).write_bytes(inputs[i])

        run("init")
        install(0)
        run("land")
        first = run("status").split()[2]
        install(order[0])
        run("new", "--on", "main")
        install(order[1])
        run("land", first)
        run("pull", "--structured")
        pending = {c["path"] for c in json.loads(run("conflicts", "--json"))}
        return {name: None if name in pending else (repo / name).read_bytes() for name in files}


if __name__ == "__main__":
    cli, repo, rev, count = sys.argv[1:]
    files = {f"case{i}" + (".rs" if case[1].endswith(".rs") else ".txt"): case
             for i, case in enumerate(history(repo, rev, count))}
    if not files:
        sys.exit("no eligible file edits")
    cli = Path(cli).resolve()
    results = replay(cli, files, (1, 2))
    if results != replay(cli, files, (1, 2)):
        sys.exit("repeat produced a different result")
    reverse = replay(cli, files, (2, 1))
    totals = Counter()
    for name, (merge, path, inputs) in files.items():
        result = results[name]
        status = "pending" if result is None else "exact" if result == inputs[3] else "different"
        totals[status] += 1
        git = reference(inputs)
        totals["git-pending" if git is None else "git-exact" if git == inputs[3] else "git-different"] += 1
        if status != "exact" or result != reverse[name]:
            print(merge, path, status, "matches-git" if result == git else "differs-from-git",
                  "asymmetric" if result != reverse[name] else "")
    print(len(files), "file edits", dict(sorted(totals.items())))
    if reverse != results:
        sys.exit("swapping the parents changed the result")
