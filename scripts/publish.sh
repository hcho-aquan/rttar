#!/usr/bin/env bash
# 在 GitHub 上创建空仓库后，一键推送 main 与所有 tag，触发 release.yml 自动发布。
# 用法: bash scripts/publish.sh [remote]     默认 remote = origin
set -euo pipefail

cd "$(dirname "$0")/.."
REMOTE=${1:-origin}
URL=$(git remote get-url "$REMOTE" 2>/dev/null || true)
if [ -z "$URL" ]; then
  echo "错误：未配置 remote '$REMOTE'，请先执行 git remote add origin git@github.com:<OWNER>/rttar.git" >&2
  exit 1
fi
echo "==> remote: $URL"

# 空仓库的 ls-remote 返回 0 但无输出；仓库不存在/无权限返回非 0。
if ! git ls-remote "$REMOTE" >/dev/null 2>&1; then
  cat >&2 <<'EOF'
错误：远程仓库不可达或尚未创建。
请先在 GitHub 创建【空】仓库（不要勾选 README / .gitignore / license）：
  https://github.com/new   → Repository name: rttar，Public，不初始化任何文件
创建完成后重新运行本脚本。
EOF
  exit 1
fi

echo "==> push main"
git push -u "$REMOTE" main
echo "==> push tags"
git push "$REMOTE" --tags

echo "==> done"
echo "已推送 tag，GitHub Actions 的 release.yml 将自动构建 4 个平台产物并创建 Release。"
echo "查看进度: https://github.com/$(echo "$URL" | sed -E 's|.*[:/]([^/]+)/([^/]+)\.git|\1/\2|')/actions"
