#!/usr/bin/env bash
# Refresh awesome-agent-skills catalog + Anthropic/Vercel bundled SKILL.md packs.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
TMP="$ROOT/.tmp/skills-sync"
SKILLS="$ROOT/agent/skills"
mkdir -p "$TMP" "$SKILLS/bundled"

# Git Bash / MSYS paths like /e/ORRRCSVS break Windows Python (becomes \\e\\ORRRCSVS).
# Prefer a native Windows path when talking to python.exe.
if command -v cygpath >/dev/null 2>&1; then
  ROOT_PY="$(cygpath -w "$ROOT")"
elif command -v wslpath >/dev/null 2>&1; then
  ROOT_PY="$(wslpath -w "$ROOT" 2>/dev/null || echo "$ROOT")"
else
  ROOT_PY="$ROOT"
fi
export ORCA_SKILLS_ROOT="$ROOT_PY"

echo "==> Repo root (bash): $ROOT"
echo "==> Repo root (python): $ORCA_SKILLS_ROOT"

echo "==> Cloning awesome-agent-skills"
rm -rf "$TMP/awesome-agent-skills"
git clone --depth 1 https://github.com/heilcheng/awesome-agent-skills.git "$TMP/awesome-agent-skills"

README="$TMP/awesome-agent-skills/README.md"
if [ ! -f "$README" ]; then
  echo "error: expected $README after clone; contents:" >&2
  ls -la "$TMP/awesome-agent-skills" >&2 || true
  exit 1
fi

python - <<'PY'
from pathlib import Path
import json, os, re

root = Path(os.environ["ORCA_SKILLS_ROOT"])
readme = root / ".tmp" / "skills-sync" / "awesome-agent-skills" / "README.md"
if not readme.is_file():
    raise SystemExit(f"README not found at {readme}")
text = readme.read_text(encoding="utf-8", errors="replace")
pat = re.compile(r"^- \[([^\]]+)\]\((https://github\.com/[^)\s]+)\)\s*[-–—]?\s*(.*)$", re.M)
items, seen = [], set()
section = subsection = ""
for line in text.splitlines():
    if line.startswith("## "):
        section, subsection = line[3:].strip(), ""
    elif line.startswith("### ") or line.startswith("#### "):
        subsection = line.lstrip("#").strip()
    m = pat.match(line)
    if not m:
        continue
    name, url, desc = m.groups()
    key = name.strip().lower()
    if key in seen:
        continue
    seen.add(key)
    slug = name.split("/")[-1].strip().lower().replace(" ", "-")
    items.append({
        "id": slug,
        "name": name.strip(),
        "description": desc.strip().rstrip("."),
        "url": url.strip(),
        "section": subsection or section,
        "source": "awesome-agent-skills",
    })
out = {
    "source": "https://github.com/heilcheng/awesome-agent-skills",
    "generated_note": "Catalog of Agent Skills indexed by awesome-agent-skills. Full SKILL.md loaded on demand via read_skill.",
    "count": len(items),
    "skills": items,
}
skills = root / "agent" / "skills"
skills.mkdir(parents=True, exist_ok=True)
(skills / "catalog.json").write_text(json.dumps(out, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
compact = [{
    "id": s["id"],
    "name": s["name"],
    "description": s["description"][:240],
    "url": s["url"],
    "section": s.get("section", ""),
    "source": "awesome-agent-skills",
} for s in items]
(skills / "catalog.compact.json").write_text(
    json.dumps({"source": out["source"], "count": len(compact), "skills": compact}, separators=(",", ":")) + "\n",
    encoding="utf-8",
)
print(f"catalog: {len(items)} skills")
PY

echo "==> Cloning anthropics/skills + vercel-labs/agent-skills"
rm -rf "$TMP/anthropics-skills" "$TMP/vercel-skills"
git clone --depth 1 --filter=blob:none --sparse https://github.com/anthropics/skills.git "$TMP/anthropics-skills"
(cd "$TMP/anthropics-skills" && git sparse-checkout set skills)
git clone --depth 1 https://github.com/vercel-labs/agent-skills.git "$TMP/vercel-skills"

copy_skill() {
  local src="$1"
  local name
  name="$(basename "$src")"
  mkdir -p "$SKILLS/bundled/$name"
  if command -v rsync >/dev/null 2>&1; then
    rsync -a --delete --exclude='.git' --exclude='*.zip' --exclude='node_modules' "$src/" "$SKILLS/bundled/$name/"
  else
    rm -rf "$SKILLS/bundled/$name"
    mkdir -p "$SKILLS/bundled/$name"
    cp -R "$src/." "$SKILLS/bundled/$name/"
  fi
}

for d in "$TMP/anthropics-skills/skills"/*/; do
  [ -f "$d/SKILL.md" ] || continue
  copy_skill "$d"
done

while IFS= read -r skill; do
  copy_skill "$(dirname "$skill")"
done < <(find "$TMP/vercel-skills/skills" -name 'SKILL.md' -maxdepth 3)

if [ -f "$TMP/anthropics-skills/THIRD_PARTY_NOTICES.md" ]; then
  cp "$TMP/anthropics-skills/THIRD_PARTY_NOTICES.md" "$SKILLS/THIRD_PARTY_NOTICES.md"
fi

python - <<'PY'
from pathlib import Path
import json, os

root = Path(os.environ["ORCA_SKILLS_ROOT"])
bundled = root / "agent" / "skills" / "bundled"

def parse_frontmatter(text: str):
    if not text.startswith("---"):
        return {}
    end = text.find("\n---", 3)
    if end < 0:
        return {}
    meta = {}
    for line in text[3:end].splitlines():
        if ":" not in line:
            continue
        k, v = line.split(":", 1)
        meta[k.strip()] = v.strip().strip('"').strip("'")
    return meta

items = []
for skill_md in sorted(bundled.glob("*/SKILL.md")):
    meta = parse_frontmatter(skill_md.read_text(encoding="utf-8", errors="replace"))
    sid = skill_md.parent.name
    items.append({
        "id": sid,
        "name": meta.get("name") or sid,
        "description": (meta.get("description") or "")[:400],
        "path": f"bundled/{sid}/SKILL.md",
        "source": "bundled",
    })
out = {
    "source": "agent/skills/bundled",
    "packs": ["anthropics/skills", "vercel-labs/agent-skills"],
    "count": len(items),
    "skills": items,
}
(root / "agent" / "skills" / "bundled_index.json").write_text(
    json.dumps(out, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
)
print(f"bundled_index: {len(items)} skills")
PY

find "$SKILLS/bundled" -name '*.zip' -delete 2>/dev/null || true
echo "==> Done. Bundled count: $(find "$SKILLS/bundled" -name SKILL.md | wc -l)"
