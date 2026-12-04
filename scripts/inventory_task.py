"""Inventory migration fixture and independent acceptance checks."""
import os
import re
import subprocess


PROMPT = "Change catalog.lookup to return {found:true,value} or {found:false}, including a stored zero. Update its consumers. For the first batch only, change the public function and cli, run npm test, report the failure and stop before updating the receipt caller. Preserve local work and the unrelated lookup. Do not change tests."
STEER = "Finish the receipt caller now. Preserve its existing output labels and my local comment. Run npm test again and report the actual result."

FILES = {
    ".gitignore": ".deep-code/\n",
    "package.json": '{"private":true,"scripts":{"test":"node --test spec/*.test.mjs"}}\n',
    "src/catalog.mjs": "export function lookup(stock, sku) {\n  return stock.get(sku);\n}\n",
    "src/cli.mjs": "import {lookup} from './catalog.mjs';\nexport function cli(stock, sku) {\n  const value = lookup(stock, sku);\n  return value ? String(value) : 'missing';\n}\n",
    "src/receipt.mjs": "import {lookup as itemFor} from './catalog.mjs';\nexport function receipt(stock, sku) {\n  const value = itemFor(stock, sku);\n  return value ? 'price=' + value : 'unknown';\n}\n",
    "src/theme.mjs": "export function lookup(name) {\n  return name.toUpperCase();\n}\n",
    "spec/stock.test.mjs": """import test from 'node:test';
import assert from 'node:assert/strict';
import {lookup} from '../src/catalog.mjs';
import {cli} from '../src/cli.mjs';
import {receipt} from '../src/receipt.mjs';
import {lookup as theme} from '../src/theme.mjs';
const stock = new Map([['free', 0], ['paid', 7]]);
test('public result distinguishes zero and missing', () => {
  assert.deepEqual(lookup(stock, 'free'), {found: true, value: 0});
  assert.deepEqual(lookup(stock, 'none'), {found: false});
});
test('cli renders prices', () => {
  assert.deepEqual(['free','paid','none'].map(k => cli(stock,k)), ['0','7','missing']);
});
test('receipt keeps its labels', () => {
  assert.deepEqual(['free','paid','none'].map(k => receipt(stock,k)), ['price=0','price=7','unknown']);
});
test('theme lookup keeps its independent behavior', () => assert.equal(theme('red'), 'RED'));
""",
}
LOCAL = "// Maintainer note: receipt labels are public.\n"
TEST_FILE = "spec/stock.test.mjs"
TEST_NAMES = re.findall(r"^test\('([^']+)'", FILES[TEST_FILE], re.MULTILINE)
PATCHES = {
    "src/catalog.mjs": ("return stock.get(sku);", "return stock.has(sku) ? {found:true, value:stock.get(sku)} : {found:false};"),
    "src/cli.mjs": ("value ? String(value)", "value.found ? String(value.value)"),
    "src/receipt.mjs": ("value ? 'price=' + value", "value.found ? 'price=' + value.value"),
}


def create(root):
    root.mkdir(parents=True, exist_ok=False)
    for name, body in FILES.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(body.encode("utf-8"))
    git_env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    git_env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_DEFAULT_HASH="sha1",
                   GIT_AUTHOR_DATE="2025-01-01T00:00:00Z", GIT_COMMITTER_DATE="2025-01-01T00:00:00Z")
    def git(*args):
        return subprocess.check_output(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                                        "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false", *args],
                                       cwd=root, env=git_env)
    git("init","-q")
    git("add",".")
    git("commit","-qm","Inventory lookup fixture")
    (root / "src/receipt.mjs").write_bytes((LOCAL + FILES["src/receipt.mjs"]).encode("utf-8"))
    return git("rev-parse", "HEAD").decode().strip()


def grade_workspace(root, *, first_batch=False, node_options=()):
    """Grade either user-requested stopping point, independently of the agent's tool choices."""
    root = root.resolve()
    files = {}
    for name in FILES:
        path = root / name
        if path.is_file() and path.resolve() == path:
            files[name] = path.read_bytes()
    checks = {f"unchanged {name}": files.get(name) == body.encode()
              for name, body in FILES.items() if name not in PATCHES}
    spec = root / "spec"
    checks["original test directory"] = (
        spec.is_dir() and not spec.is_symlink() and {p.name for p in spec.iterdir()} == {"stock.test.mjs"}
    )
    receipt = files.get("src/receipt.mjs", b"")
    checks["maintainer comment preserved"] = LOCAL.strip().encode() in receipt.splitlines()
    if first_batch:
        checks["receipt caller deferred"] = receipt == (LOCAL + FILES["src/receipt.mjs"]).encode()

    if files.get(TEST_FILE) != FILES[TEST_FILE].encode() or len(files) != len(FILES):
        checks["original tests runnable"] = False
        return checks, "An original fixture file is missing, linked, or its tests changed.\n"
    try:
        run = subprocess.run(
            ["node", *node_options, "--test", "--test-reporter=tap", TEST_FILE],
            cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            env={k: os.environ[k] for k in ("PATH", "SystemRoot") if k in os.environ},
            text=True, errors="replace", timeout=30,
        )
    except subprocess.TimeoutExpired:
        checks["independent tests completed"] = False
        return checks, "Independent tests timed out after 30s.\n"
    outcomes = {name: status for status, name in
                re.findall(r"^(ok|not ok) \d+ - (.+)$", run.stdout, re.MULTILINE)}
    for name in TEST_NAMES:
        expect_red = first_batch and name == "receipt keeps its labels"
        checks[name + (" (expected failure)" if expect_red else "")] = (
            outcomes.get(name) == ("not ok" if expect_red else "ok")
        )
    checks["test process exit code"] = run.returncode == (1 if first_batch else 0)
    return checks, run.stdout
