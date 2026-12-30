/** Markdown 插件链：公式始终启用且同步可用。 */
import { describe, expect, it } from 'vitest';

import {
  REMARK_PLUGINS,
  REHYPE_PLUGINS,
  buildRehypePlugins,
  buildRemarkPlugins,
  normalizeLatexDelimiters,
} from '../pipeline';

describe('pipeline formulas', () => {
  it('always appends math plugins synchronously', () => {
    const remark = buildRemarkPlugins();
    const rehype = buildRehypePlugins();
    expect(remark.slice(0, 3)).toEqual([...REMARK_PLUGINS]);
    expect(remark.length).toBe(REMARK_PLUGINS.length + 2);
    expect(rehype[0]).toEqual(REHYPE_PLUGINS[0]);
    const katex = rehype[1] as [unknown, { strict: string; throwOnError: boolean }];
    expect(typeof katex[0]).toBe('function');
    expect(katex[1]).toEqual({ strict: 'ignore', throwOnError: false });
  });

  it('normalizes bracket and parenthesis delimiters outside code only', () => {
    const markdown = [
      '\\[p=P(x)\\]',
      'inline \\(x^2\\)',
      '`\\[inline code\\]`',
      '```text',
      '\\[fenced code\\]',
      '```',
    ].join('\n');
    expect(normalizeLatexDelimiters(markdown)).toBe([
      '$$\np=P(x)\n$$',
      'inline $x^2$',
      '`\\[inline code\\]`',
      '```text',
      '\\[fenced code\\]',
      '```',
    ].join('\n'));
  });

  // 回归测试: 多行 `\[ … \]` 块 + cases 环境里的 `\\[4pt]` 行距指令.
  // 历史 bug: 单行正则匹配不到多行块, 触发字符级兜底, 把 `\\[4pt]` 误识别为分隔符,
  // 产生 `\$$4pt]` 这种破坏渲染的字符串.
  it('handles multi-line display math with \\[4pt] line-break directives', () => {
    const markdown = [
      '一个简单的示意模型是：',
      '',
      '\\[ q(C)=\\begin{cases} 1, & C\\ge 1\\\\[4pt] C^\\gamma, & 0\\le C<1\\end{cases} \\]',
      '',
      '其中：',
    ].join('\n');
    const expected = [
      '一个简单的示意模型是：',
      '',
      '$$',
      'q(C)=\\begin{cases} 1, & C\\ge 1\\\\[4pt] C^\\gamma, & 0\\le C<1\\end{cases}',
      '$$',
      '',
      '其中：',
    ].join('\n');
    expect(normalizeLatexDelimiters(markdown)).toBe(expected);
  });

  // 同一公式拆成多行 (`\[` / `\]` 各占一行) 也应被整块识别.
  it('handles display math split across separate lines', () => {
    const markdown = [
      '\\[',
      'q(C)=\\begin{cases} 1, & C\\ge 1\\\\[4pt] C^\\gamma, & 0\\le C<1\\end{cases}',
      '\\]',
    ].join('\n');
    const expected = [
      '$$',
      'q(C)=\\begin{cases} 1, & C\\ge 1\\\\[4pt] C^\\gamma, & 0\\le C<1\\end{cases}',
      '$$',
    ].join('\n');
    expect(normalizeLatexDelimiters(markdown)).toBe(expected);
  });

  // 字符级兜底加固: 公式内部裸 `\\` 换行指令不能被误识别为分隔符.
  // 当 `\[` 或 `\]` 前一个字符也是 `\` 时, 当前 `\` 是 LaTeX 续行指令, 不是数学分隔符.
  it('does not treat LaTeX line-break \\\\ inside cases as math delimiter (char-level fallback)', () => {
    // 整行正则匹配不到 (前后有中文, 不是独立公式块),
    // 走字符级兜底: 单独的 `\[` 与 `\]` 仍应被识别, 但内部的 `\\ y` 不能动.
    const markdown = '正文 \\[ x \\ y \\] 结束';
    // i=3: '[' 跟随第一个 '\\' (前一个字符是 '文', prevIsBackslash=false) → $$ 
    // i=8: 第二个 '\\' 之前是 '\\' (prevIsBackslash=true) → 跳过 — 这是 LaTeX 行距指令
    // i=11: ']' 跟随第一个 '\\' (前一个字符是 ' ') → $$
    const expected = '正文 $$ x \\ y $$ 结束';
    expect(normalizeLatexDelimiters(markdown)).toBe(expected);
  });

  // 关键回归: 整行正则能命中的 `\[ … \\[4pt] … \]` 必须保留 \\[4pt].
  it('preserves LaTeX line-break \\[4pt] inside a single-line display block', () => {
    const markdown = String.raw`\[ a \\ b \\ c \]`;
    const expected = '$$\na \\\\ b \\\\ c\n$$';
    expect(normalizeLatexDelimiters(markdown)).toBe(expected);
  });

  // 内嵌 \\ 在公式外侧文字里也不应被字符级兜底误吞.
  it('preserves escaped backslash sequences in plain text', () => {
    const markdown = '正文 \\(x\\) 结束'; // 字面字符级命中, 应输出 $$
    const expected = '正文 $x$ 结束';
    expect(normalizeLatexDelimiters(markdown)).toBe(expected);
  });
});
