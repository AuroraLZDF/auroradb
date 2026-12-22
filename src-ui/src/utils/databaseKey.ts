/**
 * 解析 selectedDatabase 键（格式为 "connectionId.dbName"）。
 * connectionId 不含点号，dbName 可能包含点号，因此按首个点号切分。
 */
export function splitDatabaseKey(key: string): { connectionId: string; dbName: string } {
  const dot = key.indexOf('.')
  if (dot <= 0 || dot === key.length - 1) return { connectionId: '', dbName: '' }
  return {
    connectionId: key.slice(0, dot),
    dbName: key.slice(dot + 1),
  }
}
