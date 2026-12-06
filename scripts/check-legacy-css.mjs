/* 构建红线：不允许出现老 WebView（Chrome 87）不认的 CSS 特性。
 *
 * 背景：小米9 / 老盒子这类设备的系统 WebView 停在 Chrome 87，@layer 会让整段样式失效，
 * color-mix / aspect-ratio / @container / :has 直接不生效，**选择器列表版 `:not(a, b)`
 * 会让整条规则作废**（上游 #454 就是被一条 6 参数 `:not()` 把按钮默认圆角干掉的）。
 *
 * 两道检查：
 *   ① 源码 `src/**\/*.css`：出现选择器列表 `:not(a, b)` 就报错（带行号）。这种写法
 *      进产物必炸，所以拦在源头；确实只能这么写（例如仅现代内核分支）时，在该行或
 *      上一行写注释 `legacy-css-allow: 理由` 豁免，构建继续通过。
 *   ② 产物 `dist/assets/*.css`：@layer / color-mix() / aspect-ratio / @container /
 *      :has() / oklch() 一律报错（这些是构建期就该摊平的，不该出现在产物里）。
 *
 * 命中任意一条 → 构建失败，别让它悄悄混进包里。
 */
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("../", import.meta.url));
const DIST = join(ROOT, "dist/assets");
const SRC = join(ROOT, "src");

/* 选择器列表版 `:not(a, b)`：Chrome 88 才支持，老内核会让整条规则作废。
 * 压缩产物里通常没有空格（`:not(.a,.b)`），所以按括号深度扫逗号，不能用简单正则。 */
function selectorListNots(text) {
  const hits = [];
  let from = 0;
  for (;;) {
    const at = text.indexOf(":not(", from);
    if (at === -1) return hits;
    from = at + 5;
    let depth = 1;
    let comma = false;
    for (let i = from; i < text.length && depth > 0; i += 1) {
      const ch = text[i];
      if (ch === "(") depth += 1;
      else if (ch === ")") depth -= 1;
      else if (ch === "," && depth === 1) comma = true;
    }
    if (comma) hits.push(at);
  }
}

/* 注释里的 `:not(a, b)` 只是文字，不能算违规：注释整段替换成等长空白，
 * 位置/行号保持不变，扫描时自然跳过。 */
function maskComments(text) {
  return text.replace(/\/\*[\s\S]*?\*\//g, (block) => block.replace(/[^\n]/g, " "));
}

function walkCss(dir) {
  const out = [];
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) out.push(...walkCss(full));
    else if (name.endsWith(".css")) out.push(full);
  }
  return out;
}

const hits = [];

/* ① 源码：选择器列表 :not()，允许注释豁免 */
const ALLOW = /legacy-css-allow:/;
for (const file of walkCss(SRC)) {
  const text = readFileSync(file, "utf8");
  const masked = maskComments(text);
  const lines = text.split("\n");
  const starts = [];
  let acc = 0;
  for (const line of lines) { starts.push(acc); acc += line.length + 1; }
  const lineOf = (pos) => {
    let n = 0;
    while (n + 1 < starts.length && starts[n + 1] <= pos) n += 1;
    return n;
  };
  for (const pos of selectorListNots(masked)) {
    const n = lineOf(pos);
    const here = lines[n] || "";
    const above = n > 0 ? lines[n - 1] : "";
    if (ALLOW.test(here) || ALLOW.test(above)) continue;
    hits.push({
      file: file.slice(ROOT.length),
      line: n + 1,
      what: "选择器列表 :not(a, b)",
      hint: "老内核整条规则作废（Chrome ≤87）。改用 data-* 标记或拆成串联的单参数 :not()；确实现代专用就在该行或上一行写 legacy-css-allow: 理由",
      text: here.trim().slice(0, 160),
    });
  }
}

/* ② 产物：其余老内核不吃的东西 */
const BANNED = [
  { name: "@layer", test: /@layer\b/g, hint: "CSS 级联层要摊平（见 vite.config.ts 的 postcss 插件）" },
  { name: "color-mix()", test: /color-mix\(/g, hint: "改用 8 位 hex 或 rgba()" },
  { name: "aspect-ratio", test: /aspect-ratio\s*:/g, hint: "改用百分比 padding 或显式 height/calc()" },
  { name: "@container", test: /@container\b/g, hint: "改用 @media" },
  { name: ":has(", test: /:has\(/g, hint: "改用组件加类名 / 属性选择器" },
  { name: "oklch()/oklab()", test: /oklch\(|oklab\(/g, hint: "改用 rgb() 写法" },
];

let files;
try {
  files = readdirSync(DIST).filter((name) => name.endsWith(".css"));
} catch {
  console.error("[legacy-css] 找不到 dist/assets，先跑 vite build");
  process.exit(1);
}
if (!files.length) {
  console.error("[legacy-css] dist/assets 里没有 CSS 产物");
  process.exit(1);
}

for (const file of files) {
  const text = readFileSync(join(DIST, file), "utf8");
  for (const rule of BANNED) {
    const count = (text.match(rule.test) || []).length;
    if (count) hits.push({ file: `dist/assets/${file}`, line: 0, what: `${rule.name} ×${count}`, hint: rule.hint, text: "" });
  }
}

if (hits.length) {
  console.error("[legacy-css] 还有老内核不支持的特性：");
  for (const hit of hits) {
    console.error(`  ${hit.file}${hit.line ? `:${hit.line}` : ""} —— ${hit.what} —— ${hit.hint}`);
    if (hit.text) console.error(`      ${hit.text}`);
  }
  process.exit(1);
}
console.log(`[legacy-css] 通过：源码无选择器列表 :not()，${files.length} 个 CSS 产物里没有老内核不支持的特性`);
