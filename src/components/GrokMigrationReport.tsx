import { useMemo, useState } from "react";
import { Link } from "react-router-dom";
import { Button } from "@/components/ui/button";
import type { GrokMigrationRow, SessionSummary, WorkbenchScanStatus } from "@/lib/api";

const labels = {
  continued: "新版有续聊",
  shorter: "旧版消息更多",
  diverged: "正文分歧",
  old_only: "仅见旧记录",
  unmatched: "未匹配旧记录",
  unverified: "无法核验",
  duplicate: "正文一致",
} satisfies Record<GrokMigrationRow["status"], string>;

type Props = {
  cursorRoot: string;
  progress: WorkbenchScanStatus | null;
  onPreview: (session: SessionSummary, button: HTMLButtonElement) => void;
};

export function GrokMigrationReport({ cursorRoot, progress, onPreview }: Props) {
  if (!progress?.migration || progress.state !== "completed") {
    return <p className="mt-1 text-xs text-muted-foreground">读取时会与设置中的原 Cursor 数据库进行只读对账。</p>;
  }
  return <Report key={progress.job_id} rows={progress.migration} results={progress.results} cursorRoot={cursorRoot} onPreview={onPreview} />;
}

function Report({ rows, results, cursorRoot, onPreview }: Omit<Props, "progress"> & {
  rows: GrokMigrationRow[];
  results: SessionSummary[];
}) {
  const [filter, setFilter] = useState("");
  const [query, setQuery] = useState("");
  const [limit, setLimit] = useState(30);
  const [open, setOpen] = useState(false);
  const sessions = useMemo(() => new Map(results.map(s => [s.rollout_path, s])), [results]);
  const counts = useMemo(() => {
    const map = new Map<string, number>();
    for (const row of rows) map.set(row.status, (map.get(row.status) ?? 0) + 1);
    return map;
  }, [rows]);
  const filtered = useMemo(() => {
    if (!open) return [];
    const q = query.trim().toLowerCase();
    return rows.filter(row => (!filter || filter === row.status) && (!q || row.id.toLowerCase().includes(q)
      || (row.path && sessions.get(row.path)?.title.toLowerCase().includes(q))));
  }, [rows, sessions, query, filter, open]);
  const continued = counts.get("continued") ?? 0;
  const same = counts.get("duplicate") ?? 0;
  return <details className="mt-2 min-w-0 rounded-md border bg-muted/20 text-xs" onToggle={e => setOpen(e.currentTarget.open)}>
    <summary className="cursor-pointer px-3 py-2 font-medium">
      迁移对账 · {rows.length ? `新版有续聊 ${continued} · 正文一致 ${same} · 待核对 ${rows.length - continued - same}` : "暂无可对账记录"}
    </summary>
    {open && <div className="space-y-2 border-t px-3 py-2">
      <p className="leading-relaxed text-muted-foreground">按完整会话 ID 对照用户和助手的正文顺序，不比较工具或附件。仅见旧记录不代表丢失。所有副本均保留，刷新来源可重新核对。</p>
      <p className="break-all text-muted-foreground">旧库目录 · {cursorRoot || "未配置"}　<Link className="text-foreground underline underline-offset-2" to="/cursor/sessions">查看原 Cursor 会话</Link></p>
      {rows.length > 0 && <>
        <div className="flex flex-wrap gap-2">
          <select aria-label="筛选对账状态" value={filter} onChange={e => { setFilter(e.target.value); setLimit(30); }} className="h-8 max-w-full rounded-md border bg-background px-2">
            <option value="">全部状态（{rows.length}）</option>
            {Object.entries(labels).map(([key, label]) => counts.has(key) && <option key={key} value={key}>{label}（{counts.get(key)}）</option>)}
          </select>
          <input aria-label="查找对账记录" placeholder="查找 ID 或新版标题" className="h-8 min-w-0 flex-1 basis-44 rounded-md border bg-background px-2" value={query} onChange={e => { setQuery(e.target.value); setLimit(30); }} />
        </div>
        <ul className="max-h-72 divide-y overflow-auto">
          {filtered.slice(0, limit).map(row => {
            const session = row.path ? sessions.get(row.path) : undefined;
            return <li key={row.id} className="flex flex-wrap items-center gap-x-3 gap-y-1 py-2">
              <div className="min-w-0 flex-1 basis-48">
                <div className="break-all font-medium">{session?.title || row.id}</div>
                {session?.title && <div className="break-all text-muted-foreground">{row.id}</div>}
              </div>
              <div>{labels[row.status]}{row.added != null && <strong> · 新增 {row.added} 条</strong>}
                <div className="text-muted-foreground">旧 {row.old_messages ?? "—"} 条 · 新 {row.new_messages ?? "—"} 条</div>
              </div>
              {session && <Button variant="outline" size="sm" onClick={e => onPreview(session, e.currentTarget)}>预览新版</Button>}
            </li>;
          })}
        </ul>
        {!filtered.length && <p role="status">没有匹配的对账记录。</p>}
        {limit < filtered.length && <Button size="sm" variant="outline" onClick={() => setLimit(n => n + 30)}>显示更多（{limit} / {filtered.length}）</Button>}
      </>}
    </div>}
  </details>;
}
