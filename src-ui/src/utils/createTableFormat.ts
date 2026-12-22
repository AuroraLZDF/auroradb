/**
 * SHOW CREATE TABLE 语句的格式化与语法高亮：
 * 将字段定义、索引定义、表选项分行展示，并对字段名、类型、关键字、字符串等做着色。
 * 输出 HTML 由本工具自行转义，可直接用于 v-html。
 */

type TokenKind = 'space' | 'word' | 'identifier' | 'string' | 'number' | 'comment' | 'punct'

interface SqlToken {
  kind: TokenKind
  value: string
}

const SQL_KEYWORDS = new Set([
  'CREATE', 'TABLE', 'IF', 'NOT', 'EXISTS', 'PRIMARY', 'KEY', 'UNIQUE', 'INDEX',
  'FULLTEXT', 'SPATIAL', 'FOREIGN', 'REFERENCES', 'ON', 'DELETE', 'UPDATE', 'CASCADE',
  'RESTRICT', 'SET', 'NULL', 'DEFAULT', 'AUTO_INCREMENT', 'COMMENT', 'ENGINE', 'CHARSET',
  'COLLATE', 'CHARACTER', 'CHECK', 'CONSTRAINT', 'USING', 'BTREE', 'HASH',
  'CURRENT_TIMESTAMP', 'GENERATED', 'ALWAYS', 'STORED', 'VIRTUAL', 'AS', 'UNSIGNED',
  'SIGNED', 'ZEROFILL', 'VISIBLE', 'INVISIBLE', 'ROW_FORMAT', 'KEY_BLOCK_SIZE',
  'AVG_ROW_LENGTH', 'MAX_ROWS', 'MIN_ROWS', 'PACK_KEYS', 'CHECKSUM', 'DELAY_KEY_WRITE',
  'STATS_PERSISTENT', 'STATS_AUTO_RECALC', 'STATS_SAMPLE_PAGES', 'COMPRESSION',
  'ENCRYPTION', 'PARTITION', 'BY', 'VALUES', 'LESS', 'THAN', 'MAXVALUE', 'PARTIAL',
  'SIMPLE', 'MATCH', 'WITH', 'WITHOUT', 'OIDS', 'TABLESPACE', 'INHERITS',
])

const SQL_TYPES = new Set([
  'TINYINT', 'SMALLINT', 'MEDIUMINT', 'INT', 'INTEGER', 'BIGINT',
  'DECIMAL', 'DEC', 'NUMERIC', 'FIXED', 'FLOAT', 'DOUBLE', 'REAL', 'BIT',
  'BOOL', 'BOOLEAN', 'CHAR', 'VARCHAR', 'TINYTEXT', 'TEXT', 'MEDIUMTEXT', 'LONGTEXT',
  'TINYBLOB', 'BLOB', 'MEDIUMBLOB', 'LONGBLOB', 'BINARY', 'VARBINARY',
  'DATE', 'DATETIME', 'TIMESTAMP', 'TIME', 'YEAR', 'JSON', 'GEOMETRY', 'POINT',
  'LINESTRING', 'POLYGON', 'MULTIPOINT', 'MULTILINESTRING', 'MULTIPOLYGON',
  'GEOMETRYCOLLECTION', 'ENUM', 'SET', 'SERIAL', 'BIGSERIAL', 'SMALLSERIAL',
  'UUID', 'BYTEA', 'TIMESTAMPTZ', 'INTERVAL',
])

// 索引 / 约束定义行（与普通字段定义区分，用于分组空行）
const INDEX_START_RE = /^(?:PRIMARY\s+KEY|UNIQUE(?:\s+(?:KEY|INDEX))?\b|(?:FULLTEXT|SPATIAL)?\s*(?:KEY|INDEX)\b|CONSTRAINT\b|FOREIGN\s+KEY\b|CHECK\s*\()/i

const TABLE_OPTION_KEYS = [
  'DEFAULT CHARACTER SET', 'DEFAULT CHARSET', 'DEFAULT COLLATE', 'AUTO_INCREMENT',
  'ENGINE', 'CHARSET', 'COLLATE', 'COMMENT', 'ROW_FORMAT', 'KEY_BLOCK_SIZE',
  'AVG_ROW_LENGTH', 'MAX_ROWS', 'MIN_ROWS', 'PACK_KEYS', 'CHECKSUM', 'DELAY_KEY_WRITE',
  'STATS_PERSISTENT', 'STATS_AUTO_RECALC', 'STATS_SAMPLE_PAGES', 'COMPRESSION',
  'ENCRYPTION', 'PARTITION BY', 'TABLESPACE', 'INSERT_METHOD', 'UNION', 'CONNECTION',
  'DATA DIRECTORY', 'INDEX DIRECTORY',
]

const TABLE_OPTION_KEY_RE = new RegExp(
  `^(?:${TABLE_OPTION_KEYS
    .slice()
    .sort((a, b) => b.length - a.length)
    .map(key => key.replace(/\s+/g, '\\s+'))
    .join('|')})\\b`,
  'i'
)

export function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
}

function tokenizeSql(sql: string): SqlToken[] {
  const tokens: SqlToken[] = []
  let i = 0

  while (i < sql.length) {
    const ch = sql[i]!

    if (/\s/.test(ch)) {
      let j = i + 1
      while (j < sql.length && /\s/.test(sql[j]!)) j++
      tokens.push({ kind: 'space', value: sql.slice(i, j) })
      i = j
      continue
    }

    if (ch === '-' && sql[i + 1] === '-') {
      let j = i
      while (j < sql.length && sql[j] !== '\n') j++
      tokens.push({ kind: 'comment', value: sql.slice(i, j) })
      i = j
      continue
    }

    if (ch === '/' && sql[i + 1] === '*') {
      let j = i + 2
      while (j < sql.length && !(sql[j] === '*' && sql[j + 1] === '/')) j++
      j = Math.min(sql.length, j + 2)
      tokens.push({ kind: 'comment', value: sql.slice(i, j) })
      i = j
      continue
    }

    if (ch === "'" || ch === '"' || ch === '`') {
      const quote = ch
      let j = i + 1
      while (j < sql.length) {
        if (sql[j] === '\\' && quote !== '`') {
          j += 2
          continue
        }
        if (sql[j] === quote) {
          if (sql[j + 1] === quote) {
            j += 2
            continue
          }
          j++
          break
        }
        j++
      }
      tokens.push({
        kind: quote === "'" ? 'string' : 'identifier',
        value: sql.slice(i, j),
      })
      i = j
      continue
    }

    if (/[0-9]/.test(ch)) {
      let j = i + 1
      while (j < sql.length && /[0-9.]/.test(sql[j]!)) j++
      tokens.push({ kind: 'number', value: sql.slice(i, j) })
      i = j
      continue
    }

    if (/[A-Za-z_$]/.test(ch)) {
      let j = i + 1
      while (j < sql.length && /[A-Za-z0-9_$]/.test(sql[j]!)) j++
      tokens.push({ kind: 'word', value: sql.slice(i, j) })
      i = j
      continue
    }

    tokens.push({ kind: 'punct', value: ch })
    i++
  }

  return tokens
}

function nextMeaningfulToken(tokens: SqlToken[], index: number): SqlToken | undefined {
  for (let i = index + 1; i < tokens.length; i++) {
    if (tokens[i]!.kind !== 'space') return tokens[i]
  }
  return undefined
}

function renderTokens(tokens: SqlToken[], strongFirstIdentifier = false): string {
  let strongPending = strongFirstIdentifier
  const out: string[] = []

  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i]!
    switch (token.kind) {
      case 'space':
        out.push(token.value)
        break
      case 'comment':
        out.push(`<span class="sql-comment">${escapeHtml(token.value)}</span>`)
        break
      case 'string':
        out.push(`<span class="sql-string">${escapeHtml(token.value)}</span>`)
        break
      case 'identifier':
        if (strongPending) {
          out.push(`<span class="sql-field sql-field-name">${escapeHtml(token.value)}</span>`)
          strongPending = false
        } else {
          out.push(`<span class="sql-field">${escapeHtml(token.value)}</span>`)
        }
        break
      case 'number':
        out.push(`<span class="sql-number">${escapeHtml(token.value)}</span>`)
        break
      case 'word': {
        const upper = token.value.toUpperCase()
        const isSetType = upper === 'SET' && nextMeaningfulToken(tokens, i)?.value.startsWith('(')
        if (SQL_TYPES.has(upper) && (upper !== 'SET' || isSetType)) {
          out.push(`<span class="sql-type">${escapeHtml(token.value)}</span>`)
        } else if (SQL_KEYWORDS.has(upper)) {
          out.push(`<span class="sql-keyword">${escapeHtml(token.value)}</span>`)
        } else {
          out.push(escapeHtml(token.value))
        }
        break
      }
      case 'punct':
        out.push(`<span class="sql-punctuation">${escapeHtml(token.value)}</span>`)
        break
    }
  }

  return out.join('')
}

function highlightSql(sql: string, strongFirstIdentifier = false): string {
  return renderTokens(tokenizeSql(sql), strongFirstIdentifier)
}

function findFirstTopLevelParen(sql: string): number {
  let quote: string | null = null
  for (let i = 0; i < sql.length; i++) {
    const ch = sql[i]!
    if (quote) {
      if (ch === '\\' && quote !== '`') {
        i++
        continue
      }
      if (ch === quote) {
        if (sql[i + 1] === quote) {
          i++
          continue
        }
        quote = null
      }
      continue
    }
    if (ch === "'" || ch === '"' || ch === '`') {
      quote = ch
      continue
    }
    if (ch === '(') return i
  }
  return -1
}

function findMatchingParen(sql: string, openIndex: number): number {
  let depth = 0
  let quote: string | null = null
  for (let i = openIndex; i < sql.length; i++) {
    const ch = sql[i]!
    if (quote) {
      if (ch === '\\' && quote !== '`') {
        i++
        continue
      }
      if (ch === quote) {
        if (sql[i + 1] === quote) {
          i++
          continue
        }
        quote = null
      }
      continue
    }
    if (ch === "'" || ch === '"' || ch === '`') {
      quote = ch
      continue
    }
    if (ch === '(') {
      depth++
    } else if (ch === ')') {
      depth--
      if (depth === 0) return i
    }
  }
  return -1
}

/** 按顶层逗号切分字段定义，跳过括号与引号内的逗号 */
function splitBodyItems(body: string): string[] {
  const items: string[] = []
  let depth = 0
  let quote: string | null = null
  let start = 0

  for (let i = 0; i < body.length; i++) {
    const ch = body[i]!
    if (quote) {
      if (ch === '\\' && quote !== '`') {
        i++
        continue
      }
      if (ch === quote) {
        if (body[i + 1] === quote) {
          i++
          continue
        }
        quote = null
      }
      continue
    }
    if (ch === "'" || ch === '"' || ch === '`') {
      quote = ch
      continue
    }
    if (ch === '(') {
      depth++
    } else if (ch === ')') {
      depth = Math.max(0, depth - 1)
    } else if (ch === ',' && depth === 0) {
      const item = body.slice(start, i).trim()
      if (item) items.push(item)
      start = i + 1
    }
  }

  const tail = body.slice(start).trim()
  if (tail) items.push(tail)
  return items
}

/** 按表选项关键字切分尾部选项，字符串字面量内的关键字不参与切分 */
function splitTableOptions(options: string): string[] {
  const strings: string[] = []
  const masked = options.replace(/'(?:[^'\\]|\\.|'')*'/g, match => {
    strings.push(match)
    return `\uE000${strings.length - 1}\uE000`
  })

  const parts: string[] = []
  let current = ''
  let i = 0
  while (i < masked.length) {
    const ch = masked[i]!
    if (!/\s/.test(ch)) {
      current += ch
      i++
      continue
    }
    let j = i
    while (j < masked.length && /\s/.test(masked[j]!)) j++
    // 空白后紧跟新的表选项关键字时才切分，避免把 DEFAULT CHARSET 等拆开
    const rest = masked.slice(j)
    const continuesDefault =
      current.trim().toUpperCase() === 'DEFAULT' && /^(?:CHARSET|COLLATE|CHARACTER\b)/i.test(rest)
    if (current.trim() && !continuesDefault && TABLE_OPTION_KEY_RE.test(rest)) {
      parts.push(current.trim())
      current = ''
    } else {
      current += masked.slice(i, j)
    }
    i = j
  }
  if (current.trim()) parts.push(current.trim())

  return parts.map(part =>
    part.replace(/\uE000(\d+)\uE000/g, (_match, index: string) => strings[Number(index)] ?? '')
  )
}

/**
 * 格式化并高亮 CREATE TABLE 语句，返回可直接渲染的 HTML。
 */
export function renderCreateTableHtml(rawSql: string): string {
  const sql = rawSql.replace(/\r\n/g, '\n').trim()
  if (!sql) return ''

  const openIndex = findFirstTopLevelParen(sql)
  const closeIndex = openIndex === -1 ? -1 : findMatchingParen(sql, openIndex)

  if (openIndex === -1 || closeIndex === -1) {
    return sql
      .split('\n')
      .map(line => highlightSql(line))
      .join('\n')
  }

  const headerSql = sql.slice(0, openIndex).trimEnd()
  const body = sql.slice(openIndex + 1, closeIndex)
  const options = sql.slice(closeIndex + 1).trim()

  const lines: string[] = []
  lines.push(`${highlightSql(headerSql, true)} (`)

  const items = splitBodyItems(body)
  const ordered = items.map(item => ({
    html: highlightSql(item, !INDEX_START_RE.test(item)),
    isIndex: INDEX_START_RE.test(item),
  }))

  let previousWasIndex: boolean | null = null
  ordered.forEach((line, index) => {
    if (previousWasIndex === false && line.isIndex) lines.push('')
    const comma = index < ordered.length - 1 ? '<span class="sql-punctuation">,</span>' : ''
    lines.push(`  ${line.html}${comma}`)
    previousWasIndex = line.isIndex
  })

  lines.push(')')

  if (options) {
    for (const option of splitTableOptions(options)) {
      lines.push(highlightSql(option))
    }
  }

  return lines.join('\n')
}
