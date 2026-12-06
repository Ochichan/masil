/** A `DraftSql` over Node's built-in SQLite, for tests. */
import { DatabaseSync } from "node:sqlite";
import type { DraftSql, SqlParam } from "./store";

export function nodeSql(path = ":memory:"): DraftSql & { raw: DatabaseSync } {
  const raw = new DatabaseSync(path);
  return {
    raw,
    exec: async (sql) => {
      raw.exec(sql);
    },
    run: async (sql, params: SqlParam[]) => {
      const result = raw.prepare(sql).run(...params);
      return { changes: Number(result.changes) };
    },
    all: async <T>(sql: string, params: SqlParam[]) =>
      raw.prepare(sql).all(...params) as T[],
  };
}
