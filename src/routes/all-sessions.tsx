import { SessionUsageDialog } from "@/components/SessionUsageDialog";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useLocation, useSearchParams } from "react-router-dom";
import { useSettings } from "@/stores/settings";
import { useWorkbenchSource } from "@/hooks/useWorkbenchSource";
import { workbenchSessions } from "@/lib/allSessions";
import { workbenchCache } from "@/lib/workbenchCache";
import { providerLabel, sessionProviderLabel } from "@/lib/providerTheme";
import { sessionIdentity } from "@/lib/sessionIdentity";
import { api, type SessionSummary } from "@/lib/api";
import { absoluteTime } from "@/lib/format";
import { GrokMigrationReport } from "@/components/GrokMigrationReport";
import { WorkbenchSources } from "@/components/WorkbenchSources";
import { TopBar } from "@/components/TopBar";
import { PreviewDialog, type PreviewJump } from "@/components/PreviewDialog";
import { ContentSearchDialog } from "@/components/ContentSearchDialog";
import { contentSearchCache, mergeIndexedSessions, workbenchSearchScopes } from "@/lib/workbenchContentSearch";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import { ScrollArea } from "@/components/ui/scroll-area";

const PAGE_SIZE = 50;
const selectClass = "h-9 w-full min-w-0 rounded-md border border-input bg-background px-2 text-sm";

export default function AllSessionsRoute() {
  const settings = useSettings((s) => s.settings);
  if (!settings) return null;
  return <Workbench key={JSON.stringify([settings.codex_dir, settings.claude_dir, settings.qoder_dir, settings.workbuddy_dir, settings.grok_dir, settings.pi_dir, settings.dsh_dir, settings.hermes_dir, settings.opencode_dir, settings.zcode_dir, settings.qwen_dir, settings.cline_dir, settings.copilot_dir, settings.antigravity_dir, settings.cursor_dir])} cursorRoot={settings.cursor_dir ?? ""} codexRoot={settings.codex_dir} claudeRoot={settings.claude_dir} qoderRoot={settings.qoder_dir ?? ""} workbuddyRoot={settings.workbuddy_dir ?? ""} grokRoot={settings.grok_dir ?? ""} piRoot={settings.pi_dir ?? ""} dshRoot={settings.dsh_dir ?? ""} hermesRoot={settings.hermes_dir ?? ""} opencodeRoot={settings.opencode_dir ?? ""} zcodeRoot={settings.zcode_dir ?? ""} qwenRoot={settings.qwen_dir ?? ""} clineRoot={settings.cline_dir ?? ""} copilotRoot={settings.copilot_dir ?? ""} antigravityRoot={settings.antigravity_dir ?? ""} />;
}

function Workbench({ cursorRoot, codexRoot, claudeRoot, qoderRoot, workbuddyRoot, grokRoot, piRoot, dshRoot, hermesRoot, opencodeRoot, zcodeRoot, qwenRoot, clineRoot, copilotRoot, antigravityRoot }: { cursorRoot: string; codexRoot: string; claudeRoot: string; qoderRoot: string; workbuddyRoot: string; grokRoot: string; piRoot: string; dshRoot: string; hermesRoot: string; opencodeRoot: string; zcodeRoot: string; qwenRoot: string; clineRoot: string; copilotRoot: string; antigravityRoot: string }) {
  const codex = useWorkbenchSource("codex", codexRoot, codexRoot);
  const claude = useWorkbenchSource("claude", claudeRoot, codexRoot);
  const qoder = useWorkbenchSource("qoder", qoderRoot, codexRoot);
  const workbuddy = useWorkbenchSource("workbuddy", workbuddyRoot, codexRoot);
  const grok = useWorkbenchSource("grok", grokRoot, codexRoot, cursorRoot);
  const dsh = useWorkbenchSource("dsh", dshRoot, codexRoot);
  const hermes = useWorkbenchSource("hermes", hermesRoot, codexRoot);
  const opencode = useWorkbenchSource("opencode", opencodeRoot, codexRoot);
  const zcode = useWorkbenchSource("zcode", zcodeRoot, codexRoot);
  const qwen = useWorkbenchSource("qwen", qwenRoot, codexRoot);
  const cline = useWorkbenchSource("cline", clineRoot, codexRoot);
  const copilot = useWorkbenchSource("copilot", copilotRoot, codexRoot);
  const antigravity = useWorkbenchSource("antigravity", antigravityRoot, codexRoot);
  const pi = useWorkbenchSource("pi", piRoot, codexRoot);
  const [savedView] = useState(() => workbenchCache.view(codexRoot, claudeRoot, qoderRoot, workbuddyRoot, grokRoot, piRoot, dshRoot, hermesRoot, opencodeRoot, zcodeRoot, qwenRoot, clineRoot, copilotRoot, antigravityRoot, cursorRoot));
  const [indexed, setIndexed] = useState(savedView.indexed);
  const [indexLoading, setIndexLoading] = useState(false);
  const [indexError, setIndexError] = useState("");
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  const loadIndexed = async () => {
    if (indexLoading) return;
    setIndexLoading(true); setIndexError("");
    try {
      const snapshot = await api.cachedWorkbenchSessions(codexRoot, claudeRoot, qoderRoot, workbuddyRoot, grokRoot, piRoot, qwenRoot, copilotRoot);
      if (!mounted.current) return;
      savedView.indexed = snapshot;
      setIndexed(snapshot);
    } catch (error) {
      if (mounted.current) setIndexError(error instanceof Error ? error.message : String(error));
    } finally { if (mounted.current) setIndexLoading(false); }
  };
  const location = useLocation();
  // An explicit URL is authoritative; ordinary sidebar navigation restores the last view.
  const [initialSearch] = useState(() => location.search ? location.search.slice(1) : savedView.search);
  const [params, setParams] = useSearchParams(initialSearch);
  const restoredUrl = useRef(false);
  useLayoutEffect(() => {
    if (restoredUrl.current) return;
    restoredUrl.current = true;
    if (!location.search && initialSearch) setParams(initialSearch, { replace: true });
  }, [initialSearch, location.search, setParams]);
  const [preview, setPreview] = useState<SessionSummary | null>(null);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [contentSearchOpen, setContentSearchOpen] = useState(false);
  const [usageOpen, setUsageOpen] = useState(false);
  const [previewJump, setPreviewJump] = useState<PreviewJump | null>(null);
  const previewButton = useRef<HTMLButtonElement | null>(null);
  const viewport = useRef<HTMLDivElement>(null);
  const [page, setPage] = useState(() => initialSearch === savedView.search ? savedView.page : 0);
  const [initialScroll] = useState(() => initialSearch === savedView.search ? savedView.scrollTop : 0);
  const query = params.get("q") ?? "";
  const provider = ["codex", "claude", "qoder", "workbuddy", "grok", "pi", "dsh", "hermes", "opencode", "zcode", "qwen", "cline", "copilot", "antigravity"].includes(params.get("provider") ?? "") ? params.get("provider")! : "";
  const project = params.get("project") ?? "";
  const archive = ["active", "archived"].includes(params.get("archive") ?? "") ? params.get("archive")! : "";
  const live = useMemo(() => [...codex.sessions, ...claude.sessions, ...qoder.sessions, ...workbuddy.sessions, ...grok.sessions, ...pi.sessions, ...dsh.sessions, ...hermes.sessions, ...opencode.sessions, ...zcode.sessions, ...qwen.sessions, ...cline.sessions, ...copilot.sessions, ...antigravity.sessions], [codex.sessions, claude.sessions, qoder.sessions, workbuddy.sessions, grok.sessions, pi.sessions, dsh.sessions, hermes.sessions, opencode.sessions, zcode.sessions, qwen.sessions, cline.sessions, copilot.sessions, antigravity.sessions]);
  const all = useMemo(() => mergeIndexedSessions(live, indexed?.sessions ?? [], [
    ...(codex.checkedAt ? ["codex"] : []), ...(claude.checkedAt ? ["claude"] : []),
    ...(qoder.checkedAt ? ["qoder"] : []), ...(workbuddy.checkedAt ? ["workbuddy"] : []),
    ...(grok.checkedAt ? ["grok"] : []), ...(pi.checkedAt ? ["pi"] : []),
    ...(qwen.checkedAt ? ["qwen"] : []), ...(copilot.checkedAt ? ["copilot"] : []),
  ]), [live, indexed, codex.checkedAt, claude.checkedAt, qoder.checkedAt, workbuddy.checkedAt, grok.checkedAt, pi.checkedAt, qwen.checkedAt, copilot.checkedAt]);
  const filtered = useMemo(() => workbenchSessions(all, { query, provider, project, archive }), [all, query, provider, project, archive]);
  const contentScopes = useMemo(() => workbenchSearchScopes(filtered), [filtered]);
  const contentScopeKey = JSON.stringify([codexRoot, claudeRoot, qoderRoot, workbuddyRoot, grokRoot, piRoot, dshRoot, hermesRoot, opencodeRoot, zcodeRoot, qwenRoot, clineRoot, copilotRoot, antigravityRoot, cursorRoot, query, provider, project, archive, contentScopes]);
  const retainedContent = useMemo(() => contentSearchCache(contentScopeKey), [contentScopeKey]);
  const projects = useMemo(() => [...new Set(all.map((s) => s.cwd).filter(Boolean))].sort(), [all]);
  const pages = Math.max(1, Math.ceil(filtered.length / PAGE_SIZE));
  const currentPage = Math.min(page, pages - 1);
  const search = params.toString();
  useLayoutEffect(() => {
    const element = viewport.current;
    if (element) element.scrollTop = initialScroll;
    return () => { if (element) savedView.scrollTop = element.scrollTop; };
  }, [savedView, initialScroll]);
  useLayoutEffect(() => {
    savedView.search = search;
    savedView.page = currentPage;
  }, [savedView, search, currentPage]);
  const busy = codex.state === "loading" || claude.state === "loading" || qoder.state === "loading" || workbuddy.state === "loading" || grok.state === "loading" || pi.state === "loading" || dsh.state === "loading" || hermes.state === "loading" || opencode.state === "loading" || zcode.state === "loading" || qwen.state === "loading" || cline.state === "loading" || copilot.state === "loading" || antigravity.state === "loading";
  const openPreview = (session: SessionSummary, button: HTMLButtonElement) => {
    previewButton.current = button;
    setPreview(session);
    setPreviewOpen(true);
  };
  const migrationReport = <GrokMigrationReport
    cursorRoot={cursorRoot}
    progress={grok.state === "ready" ? grok.progress : null}
    onPreview={openPreview}
  />;
  const sources = [{ name: "Codex", root: codexRoot, data: codex }, { name: "Claude", root: claudeRoot, data: claude }, { name: "Qoder CLI", root: qoderRoot, data: qoder }, { name: "WorkBuddy", root: workbuddyRoot, data: workbuddy }, { name: providerLabel("grok"), root: grokRoot, data: grok, supplement: migrationReport }, { name: "Pi", root: piRoot, data: pi },{name:"DeepSeek Harness",root:dshRoot,data:dsh},{name:"Hermes Agent",root:hermesRoot,data:hermes},{name:"OpenCode",root:opencodeRoot,data:opencode},{name:"ZCode",root:zcodeRoot,data:zcode},{name:"Qwen Code",root:qwenRoot,data:qwen}, {name:"Cline CLI/Desktop",root:clineRoot,data:cline}, {name:"GitHub Copilot CLI",root:copilotRoot,data:copilot}, {name:"Antigravity",root:antigravityRoot,data:antigravity}];
  const filter = (name: string, value: string) => {
    setParams((old) => { const next = new URLSearchParams(old); if (value) next.set(name, value); else next.delete(name); return next; }, { replace: true });
    setPage(0);
  };
  const refresh = () => { for (const source of sources) if (source.root) void source.data.refresh(); };

  return <>
    <TopBar title="全部会话" stats={`${filtered.length} 条`} refreshing={busy} onRefresh={refresh} showListTools={false} />
    <ScrollArea className="min-h-0 flex-1" viewportRef={viewport}>
      <div className="space-y-5 p-4 md:p-6">
        <p className="text-sm text-muted-foreground">在一处查找已支持来源的本地会话。选择读取来源后开始；预览为只读。</p>
        <WorkbenchSources sources={sources} view={savedView} selectedName={providerLabel(provider)} />
        <div className="space-y-2 rounded-lg border p-3 text-xs text-muted-foreground">
          <div className="flex flex-wrap items-center gap-3">
            <Button size="sm" variant="outline" disabled={indexLoading || busy || (!codexRoot && !claudeRoot && !qoderRoot && !workbuddyRoot && !grokRoot && !piRoot && !qwenRoot && !copilotRoot)} onClick={() => void loadIndexed()}>{indexLoading ? "正在载入索引…" : "载入已索引会话"}</Button>
            <span>Codex、Claude、Qoder、WorkBuddy、旧版 Grok CLI、Pi、Qwen、Copilot CLI 的正文索引保存在本机。新版 Grok Build Agents 需读取来源后实时搜索。</span>
          </div>
          {indexed && <p role="status">已载入 {indexed.sessions.length} 条索引记录{indexed.index_updated_at_ms ? " · 最近写入 " + new Date(indexed.index_updated_at_ms).toLocaleString() : ""}。这是历史列表；搜索时检查文件变化，新会话请读取来源。</p>}
          {indexError && <p role="alert" className="break-all text-destructive">{indexError}</p>}
        </div>
        <div className="grid min-w-0 gap-3 sm:grid-cols-2 xl:grid-cols-4">
          <label className="min-w-0 space-y-1 text-xs">搜索标题、首条消息、ID 或路径<Input aria-label="搜索会话" value={query} onChange={(e) => filter("q", e.target.value)} placeholder="不搜索全部正文" /></label>
          <label className="min-w-0 space-y-1 text-xs">来源<select aria-label="来源" className={selectClass} value={provider} onChange={(e) => filter("provider", e.target.value)}><option value="">所有来源</option><option value="codex">Codex</option><option value="claude">Claude</option><option value="qoder">Qoder CLI</option><option value="workbuddy">WorkBuddy</option><option value="grok">{providerLabel("grok")}</option><option value="pi">Pi</option><option value="dsh">DeepSeek Harness</option><option value="hermes">Hermes Agent</option><option value="opencode">OpenCode</option><option value="zcode">ZCode</option><option value="qwen">Qwen Code</option><option value="cline">Cline CLI/Desktop</option><option value="copilot">GitHub Copilot CLI</option><option value="antigravity">Antigravity</option></select></label>
          <label className="min-w-0 space-y-1 text-xs">项目路径<select aria-label="项目路径" className={selectClass} value={project} onChange={(e) => filter("project", e.target.value)}><option value="">所有项目</option>{project && !projects.includes(project) && <option value={project}>{project}（尚无结果）</option>}{projects.map((cwd) => <option key={cwd} value={cwd}>{cwd}</option>)}</select></label>
          <label className="min-w-0 space-y-1 text-xs">归档状态<select aria-label="归档状态" className={selectClass} value={archive} onChange={(e) => filter("archive", e.target.value)}><option value="">全部状态</option><option value="active">未归档</option><option value="archived">已归档</option></select></label>
        </div>
        <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground"><span>按更新时间降序 · 共 {filtered.length} 条 · 每页 {PAGE_SIZE} 条</span>{(query || provider || project || archive) && <Button size="sm" variant="ghost" onClick={() => { setParams({}); setPage(0); }}>清除筛选</Button>}</div>
        <div className="flex flex-wrap items-center gap-3"><Button variant="outline" disabled={!filtered.length || busy} onClick={() => setContentSearchOpen(true)}>搜索正文</Button><Button variant="outline" disabled={!filtered.length || busy} onClick={() => setUsageOpen(true)}>用量与成本</Button><span className="text-xs text-muted-foreground">手动搜索当前筛选范围内全部会话的用户与助手消息，不限于当前页。</span></div>
        {!filtered.length && <p role="status" className="rounded-lg border border-dashed p-8 text-center text-sm text-muted-foreground">{busy ? "正在读取来源，请稍候…" : provider === "grok" && grok.state === "idle" ? (grokRoot ? "请先在上方读取 Grok Build 来源。" : "请先在「配置来源」设置 Grok Build Agents 与 CLI 目录。") : all.length ? "没有符合筛选条件的会话。" : sources.every((s) => s.data.state === "idle") ? "展开未使用来源选择读取，或使用顶部刷新读取已配置的来源。" : "当前没有可显示的会话，请检查来源状态或重试。"}</p>}
        <section aria-label="统一会话列表" className="space-y-2">
          {filtered.slice(currentPage * PAGE_SIZE, (currentPage + 1) * PAGE_SIZE).map((session) => <article key={sessionIdentity(session)} className="min-w-0 rounded-lg border p-4">
            <div className="flex flex-wrap items-center gap-2"><Badge variant="outline">{sessionProviderLabel(session)}</Badge>{session.archived && <Badge variant="secondary">已归档</Badge>}<span className="ml-auto text-xs text-muted-foreground">{absoluteTime(session.updated_at)}</span></div>
            <Button variant="link" className="mt-1 h-auto max-w-full whitespace-normal break-all px-0 text-left" onClick={(event) => openPreview(session, event.currentTarget)}>{session.title || session.first_user_message || "未命名会话"}</Button>
            <p className="line-clamp-2 break-all text-sm text-muted-foreground">{session.first_user_message}</p>
            <p className="mt-2 break-all text-xs text-muted-foreground">项目：{session.cwd || "未记录项目路径"}</p>
            <p className="mt-1 break-all font-mono text-xs text-muted-foreground">ID：{session.id}</p>
          </article>)}
        </section>
        {pages > 1 && <nav aria-label="会话分页" className="flex items-center justify-center gap-3"><Button variant="outline" disabled={currentPage === 0} onClick={() => { setPage(currentPage - 1); viewport.current?.scrollTo({ top: 0 }); }}>上一页</Button><span className="text-sm">{currentPage + 1} / {pages}</span><Button variant="outline" disabled={currentPage + 1 >= pages} onClick={() => { setPage(currentPage + 1); viewport.current?.scrollTo({ top: 0 }); }}>下一页</Button></nav>}
      </div>
    </ScrollArea>
    <SessionUsageDialog key={`usage:${contentScopeKey}`} open={usageOpen} onOpenChange={setUsageOpen} sessions={filtered} codexDir={codexRoot} claudeDir={claudeRoot} />
    <ContentSearchDialog key={contentScopeKey} open={contentSearchOpen} onOpenChange={setContentSearchOpen} provider="codex" codexDir={codexRoot} claudeDir={claudeRoot} qoderDir={qoderRoot} workbuddyDir={workbuddyRoot} grokDir={grokRoot} piDir={piRoot} dshDir={dshRoot} hermesDir={hermesRoot} zcodeDir={zcodeRoot} qwenDir={qwenRoot} clineDir={clineRoot} copilotDir={copilotRoot} antigravityDir={antigravityRoot} opencodeDir={opencodeRoot} cursorDir="" showSubagentSessions={false} showArchivedSessions={archive === "archived"} rolloutPaths={[]} workbenchScopes={contentScopes} retained={retainedContent} onOpenResult={(session, match, text) => { setPreviewJump({ eventIndex: match.event_index, eventOffset: match.event_offset, query: text }); setPreview(session); setPreviewOpen(true); }} />
    {preview && <PreviewDialog key={`${sessionIdentity(preview)}:${previewJump?.eventIndex ?? ""}`} readOnly open={previewOpen} session={preview} initialJump={previewJump} allSessions={all.filter((s) => s.provider === preview.provider)} onOpenChange={(open) => { if (!open) { setPreviewOpen(false); if (previewJump) { setPreviewJump(null); setContentSearchOpen(true); } else requestAnimationFrame(() => previewButton.current?.focus({ preventScroll: true })); } }} />}
  </>;
}
