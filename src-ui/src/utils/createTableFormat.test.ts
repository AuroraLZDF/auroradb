import { describe, it, expect } from 'vitest'
import { renderCreateTableHtml } from './createTableFormat'

describe('renderCreateTableHtml', () => {
  it('按字段/索引/表选项分行，并高亮字段名与类型', () => {
    const sql =
      "CREATE TABLE `video_tasks` (`id` bigint(20) unsigned NOT NULL AUTO_INCREMENT COMMENT '主键', `status` enum('pending','done') NOT NULL DEFAULT 'pending', PRIMARY KEY (`id`), KEY `idx_status` (`status`)) ENGINE=InnoDB AUTO_INCREMENT=21 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"
    const html = renderCreateTableHtml(sql)

    expect(html).toContain('<span class="sql-field sql-field-name">`id`</span>')
    expect(html).toContain('<span class="sql-type">bigint</span>')
    expect(html).toContain('<span class="sql-keyword">AUTO_INCREMENT</span>')
    expect(html).toContain("<span class=\"sql-string\">'pending'</span>")
    // enum 内的逗号不应切分字段
    expect(html).toContain(
      '<span class="sql-type">enum</span><span class="sql-punctuation">(</span><span class="sql-string">\'pending\'</span><span class="sql-punctuation">,</span><span class="sql-string">\'done\'</span><span class="sql-punctuation">)</span>'
    )
    // 索引行与表选项各自成行
    const lines = html.split('\n')
    expect(lines[0]).toBe(
      '<span class="sql-keyword">CREATE</span> <span class="sql-keyword">TABLE</span> <span class="sql-field sql-field-name">`video_tasks`</span> ('
    )
    // 字段定义与索引定义间有空行
    expect(html).toContain('\n\n  <span class="sql-keyword">PRIMARY</span>')
    expect(lines).toContain(')')
    expect(lines).toContain('<span class="sql-keyword">ENGINE</span><span class="sql-punctuation">=</span>InnoDB')
    expect(lines).toContain(
      '<span class="sql-keyword">AUTO_INCREMENT</span><span class="sql-punctuation">=</span><span class="sql-number">21</span>'
    )
    expect(lines).toContain(
      '<span class="sql-keyword">DEFAULT</span> <span class="sql-keyword">CHARSET</span><span class="sql-punctuation">=</span>utf8mb4'
    )
    expect(lines).toContain(
      '<span class="sql-keyword">COLLATE</span><span class="sql-punctuation">=</span>utf8mb4_unicode_ci'
    )
  })

  it('字符串内的逗号与括号不会破坏切分', () => {
    const sql =
      "CREATE TABLE `t` (`a` varchar(10) NOT NULL DEFAULT 'x,y' COMMENT '含逗号,和(括号)的注释', `b` int NOT NULL) ENGINE=InnoDB COMMENT='表注释, 含 ENGINE= 字样'"
    const html = renderCreateTableHtml(sql)

    expect(html).toContain('`a`')
    expect(html).toContain('`b`')
    expect(html).toContain("<span class=\"sql-string\">'表注释, 含 ENGINE= 字样'</span>")
    const lines = html.split('\n')
    expect(lines.filter(line => line.startsWith('  ')).length).toBe(2)
  })

  it('转义 HTML 特殊字符，避免注入', () => {
    const html = renderCreateTableHtml(
      "CREATE TABLE `t` (`a` varchar(10) COMMENT '<script>alert(1)</script>')"
    )
    expect(html).not.toContain('<script>')
    expect(html).toContain('&lt;script&gt;alert(1)&lt;/script&gt;')
  })

  it('无括号语句降级为按行高亮', () => {
    const html = renderCreateTableHtml('SELECT 1')
    expect(html).toContain('<span class="sql-number">1</span>')
  })
})
