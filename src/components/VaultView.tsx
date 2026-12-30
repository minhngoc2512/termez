import { useEffect, useMemo, useRef, useState } from "react";
import {
  Plus, Search, KeyRound, Eye, EyeOff, Copy, Pencil, Trash2, Timer, Terminal,
  Download, FolderKey, Folder, FolderPlus, ChevronRight, ChevronDown, FilePlus, Loader2, Paperclip,
} from "lucide-react";
import { api, VaultEntry } from "../lib/ipc";
import { copyClearing } from "../lib/passwords";
import { confirmDialog, promptDialog } from "../lib/dialogs";
import { hostActions } from "../lib/hostActions";
import { useStore } from "../store";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { cn } from "@/lib/utils";
import { EntryFiles } from "./EntryFiles";
import { EntryForm } from "./EntryForm";
import { ImportDialog } from "./ImportDialog";

const ALL = "\u0000all";
const UNGROUPED = "\u0000ungrouped";

interface TreeNode {
  name: string;
  path: string;
  count: number;
  children: TreeNode[];
}

type MenuTarget =
  | { kind: "root" }
  | { kind: "ungrouped" }
  | { kind: "folder"; path: string };

function fmtDate(v: unknown): string {
  if (v == null || v === "") return "—";
  let d: Date;
  if (typeof v === "number") d = new Date(v < 1e12 ? v * 1000 : v);
  else {
    const s = String(v);
    const n = Number(s);
    d = Number.isFinite(n) && /^\d+$/.test(s) ? new Date(n < 1e12 ? n * 1000 : n) : new Date(s);
  }
  return isNaN(d.getTime()) ? String(v).slice(0, 10) : d.toLocaleDateString();
}

function buildTree(paths: Set<string>, counts: Map<string, number>): TreeNode[] {
  const roots: TreeNode[] = [];
  const index = new Map<string, TreeNode>();
  // Expand every path into all its ancestor paths.
  const all = new Set<string>();
  for (const p of paths) {
    const parts = p.split("/");
    for (let i = 1; i <= parts.length; i++) all.add(parts.slice(0, i).join("/"));
  }
  for (const path of [...all].sort()) {
    const parts = path.split("/");
    const node: TreeNode = { name: parts[parts.length - 1], path, count: counts.get(path) || 0, children: [] };
    index.set(path, node);
    if (parts.length === 1) roots.push(node);
    else index.get(parts.slice(0, -1).join("/"))?.children.push(node);
  }
  const sortRec = (nodes: TreeNode[]) => {
    nodes.sort((a, b) => a.name.localeCompare(b.name));
    nodes.forEach((n) => sortRec(n.children));
  };
  sortRec(roots);
  return roots;
}

function TotpBadge({ id }: { id: string }) {
  const [code, setCode] = useState("……");
  const [remaining, setRemaining] = useState(0);
  useEffect(() => {
    let alive = true;
    async function fetchCode() {
      try {
        const r = await api.entryTotpCode(id);
        if (alive) { setCode(r.code); setRemaining(r.remaining); }
      } catch { /* no totp */ }
    }
    fetchCode();
    const t = setInterval(() => {
      setRemaining((r) => { if (r <= 1) { fetchCode(); return 30; } return r - 1; });
    }, 1000);
    return () => { alive = false; clearInterval(t); };
  }, [id]);
  return (
    <button
      onClick={() => copyClearing(code)}
      className="flex items-center gap-2 rounded-md border border-border bg-background px-2.5 py-1.5 font-mono hover:border-slate-600"
      title="Copy code"
    >
      <Timer className="size-4 text-primary" />
      <span className="tracking-widest">{code}</span>
      <span className="text-xs text-muted-foreground">{remaining}s</span>
    </button>
  );
}

export function VaultView() {
  const entries = useStore((s) => s.entries);
  const hosts = useStore((s) => s.hosts);
  const vaultFolders = useStore((s) => s.vaultFolders);
  const refresh = useStore((s) => s.refresh);
  const [q, setQ] = useState("");
  const [folder, setFolder] = useState<string>(ALL);
  const [selId, setSelId] = useState<string | null>(null);
  const [pw, setPw] = useState<string | null>(null);
  const [formOpen, setFormOpen] = useState(false);
  const [editing, setEditing] = useState<VaultEntry | null>(null);
  const [initialFolder, setInitialFolder] = useState<string | undefined>(undefined);
  const [importOpen, setImportOpen] = useState(false);
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [menu, setMenu] = useState<{ x: number; y: number; target: MenuTarget } | null>(null);
  const [folderDialog, setFolderDialog] = useState<{ parent?: string } | null>(null);
  const [folderName, setFolderName] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const detailRef = useRef<HTMLDivElement>(null);
  const [dropOver, setDropOver] = useState(false);
  const [fileCounts, setFileCounts] = useState<Record<string, number>>({});
  const loadCounts = () => api.entryFileCounts().then(setFileCounts).catch(() => {});
  useEffect(() => { loadCounts(); }, [entries]);

  const CLIP_MS = 10000;
  const [clip, setClip] = useState<{ msg: string; endAt: number } | null>(null);
  const [, setTick] = useState(0);

  const sel = entries.find((e) => e.id === selId) ?? null;
  useEffect(() => setPw(null), [selId]);

  // Toast + thanh đếm lùi cho biết clipboard còn hiệu lực bao lâu.
  useEffect(() => {
    if (!clip) return;
    const iv = window.setInterval(() => {
      if (Date.now() >= clip.endAt) setClip(null);
      else setTick((t) => t + 1);
    }, 100);
    return () => window.clearInterval(iv);
  }, [clip]);

  function copied(msg: string) {
    setClip({ msg, endAt: Date.now() + CLIP_MS });
  }

  // Phím tắt kiểu KeePassXC: Ctrl+C copy password, Ctrl+U copy URL (xóa sau 10s).
  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (!(e.ctrlKey || e.metaKey) || e.altKey || e.shiftKey) return;
      const t = e.target as HTMLElement | null;
      const editable = !!t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.isContentEditable);
      const k = e.key.toLowerCase();
      if (k === "c" && !editable) {
        if (!sel) return;
        e.preventDefault();
        api.entryPassword(sel.id)
          .then((p) => { copyClearing(p, CLIP_MS); copied("Password copied"); })
          .catch(() => {});
      } else if (k === "u") {
        if (!sel?.url) return;
        e.preventDefault();
        copyClearing(sel.url, CLIP_MS);
        copied("URL copied");
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [sel]);
  useEffect(() => {
    if (!menu) return;
    const close = () => setMenu(null);
    window.addEventListener("click", close);
    window.addEventListener("keydown", close);
    return () => { window.removeEventListener("click", close); window.removeEventListener("keydown", close); };
  }, [menu]);

  const counts = useMemo(() => {
    const m = new Map<string, number>();
    for (const e of entries) {
      const k = e.folder?.trim() || UNGROUPED;
      m.set(k, (m.get(k) || 0) + 1);
    }
    return m;
  }, [entries]);

  const tree = useMemo(() => {
    const paths = new Set<string>();
    for (const e of entries) { const f = e.folder?.trim(); if (f) paths.add(f); }
    for (const f of vaultFolders) if (f) paths.add(f);
    return buildTree(paths, counts);
  }, [entries, vaultFolders, counts]);

  const ungroupedCount = counts.get(UNGROUPED) || 0;

  const rows = useMemo(() => {
    const s = q.trim().toLowerCase();
    return entries
      .filter((e) => {
        // Khi đang tìm kiếm → tìm trên TOÀN BỘ vault (bỏ qua folder đang chọn),
        // giống KeePassXC; nếu không thì lọc theo folder đang chọn.
        if (s) {
          return (
            e.title.toLowerCase().includes(s) ||
            (e.username ?? "").toLowerCase().includes(s) ||
            (e.url ?? "").toLowerCase().includes(s) ||
            (e.tags ?? "").toLowerCase().includes(s)
          );
        }
        const fk = e.folder?.trim() || UNGROUPED;
        if (folder === UNGROUPED && fk !== UNGROUPED) return false;
        if (folder !== ALL && folder !== UNGROUPED && fk !== folder) return false;
        return true;
      })
      .sort((a, b) => a.title.localeCompare(b.title));
  }, [entries, q, folder]);

  async function reveal() {
    if (!sel) return;
    if (pw !== null) return setPw(null);
    setPw(await api.entryPassword(sel.id).catch(() => ""));
  }
  async function del(en: VaultEntry) {
    if (!(await confirmDialog({ title: "Delete entry", message: `Delete entry "${en.title}"${fileCounts[en.id] ? ` and its ${fileCounts[en.id]} attached file${fileCounts[en.id] === 1 ? "" : "s"}` : ""}?`, confirmText: "Delete", danger: true }))) return;
    setBusy("Deleting entry…");
    try {
      await api.deleteEntry(en.id);
      if (selId === en.id) setSelId(null);
      await refresh();
    } finally {
      setBusy(null);
    }
  }

  function newEntry(inFolder?: string) {
    setEditing(null);
    setInitialFolder(inFolder);
    setFormOpen(true);
  }
  function newSubfolder(parent?: string) {
    setFolderName("");
    setFolderDialog({ parent });
  }
  async function submitFolder() {
    const clean = folderName.trim().replace(/\//g, "-");
    if (!clean) return;
    const parent = folderDialog?.parent;
    const path = parent ? `${parent}/${clean}` : clean;
    await api.createVaultFolder(path);
    if (parent) setExpanded((s) => new Set(s).add(parent));
    setFolderDialog(null);
    refresh();
  }
  async function renameFolder(path: string) {
    const cut = path.lastIndexOf("/");
    const parent = cut >= 0 ? path.slice(0, cut) : "";
    const curName = cut >= 0 ? path.slice(cut + 1) : path;
    const name = await promptDialog({
      title: "Rename folder",
      message: `Rename "${path}"`,
      initial: curName,
      confirmText: "Rename",
    });
    const clean = name?.trim().replace(/\//g, "-");
    if (!clean || clean === curName) return;
    const newPath = parent ? `${parent}/${clean}` : clean;
    await api.renameVaultFolder(path, newPath);
    if (folder === path || folder.startsWith(path + "/")) {
      setFolder(newPath + folder.slice(path.length));
    }
    setExpanded((s) => {
      const n = new Set<string>();
      for (const p of s) {
        if (p === path) n.add(newPath);
        else if (p.startsWith(path + "/")) n.add(newPath + p.slice(path.length));
        else n.add(p);
      }
      return n;
    });
    refresh();
  }
  async function deleteFolder(path: string) {
    const inside = entries.filter((en) => {
      const f = en.folder?.trim() || "";
      return f === path || f.startsWith(path + "/");
    }).length;
    const msg = inside > 0
      ? `Delete folder "${path}" and its ${inside} entr${inside === 1 ? "y" : "ies"}? This cannot be undone.`
      : `Delete folder "${path}"?`;
    if (!(await confirmDialog({ title: "Delete folder", message: msg, confirmText: "Delete", danger: true }))) return;
    setBusy(inside > 0 ? `Deleting folder and ${inside} entr${inside === 1 ? "y" : "ies"}…` : "Deleting folder…");
    try {
      await api.deleteVaultFolder(path);
      if (folder === path || folder.startsWith(path + "/")) setFolder(ALL);
      if (sel && (() => { const f = sel.folder?.trim() || ""; return f === path || f.startsWith(path + "/"); })()) setSelId(null);
      await refresh();
    } finally {
      setBusy(null);
    }
  }

  function openMenu(e: React.MouseEvent, target: MenuTarget) {
    e.preventDefault();
    e.stopPropagation();
    setMenu({ x: e.clientX, y: e.clientY, target });
  }
  function toggleExpand(path: string, e: React.MouseEvent) {
    e.stopPropagation();
    setExpanded((s) => { const n = new Set(s); n.has(path) ? n.delete(path) : n.add(path); return n; });
  }

  const linkedHost = sel?.linked_host_id ? hosts.find((h) => h.id === sel.linked_host_id) : null;

  const renderNode = (node: TreeNode, depth: number): React.ReactNode => {
    const hasKids = node.children.length > 0;
    const isOpen = expanded.has(node.path);
    return (
      <div key={node.path}>
        <button
          onClick={() => { setFolder(node.path); setQ(""); }}
          onContextMenu={(e) => openMenu(e, { kind: "folder", path: node.path })}
          style={{ paddingLeft: 8 + depth * 14 }}
          className={cn(
            "flex w-full items-center gap-1.5 rounded-md py-1.5 pr-2 text-sm transition-colors",
            folder === node.path ? "bg-primary/15 font-medium text-primary" : "text-muted-foreground hover:bg-accent hover:text-foreground"
          )}
        >
          <span
            onClick={hasKids ? (e) => toggleExpand(node.path, e) : undefined}
            className={cn("flex size-4 shrink-0 items-center justify-center", !hasKids && "opacity-0")}
          >
            {isOpen ? <ChevronDown className="size-3.5" /> : <ChevronRight className="size-3.5" />}
          </span>
          <Folder className="size-4 shrink-0" />
          <span className="flex-1 truncate text-left">{node.name}</span>
          {node.count > 0 && <span className="text-xs tabular-nums opacity-70">{node.count}</span>}
        </button>
        {hasKids && isOpen && node.children.map((c) => renderNode(c, depth + 1))}
      </div>
    );
  };

  return (
    <div className="flex h-full flex-col bg-background">
      {busy && (
        <div className="fixed inset-0 z-[60] flex items-center justify-center bg-background/60 backdrop-blur-sm">
          <div className="flex items-center gap-3 rounded-xl border border-border bg-card px-5 py-4 shadow-lg">
            <Loader2 className="size-5 animate-spin text-primary" />
            <span className="text-sm">{busy}</span>
          </div>
        </div>
      )}

      {/* Toolbar */}
      <div className="flex items-center gap-2 border-b border-border px-4 py-2.5">
        <h1 className="text-base font-semibold">Passwords</h1>
        <div className="ml-3 flex flex-1 items-center gap-2 rounded-lg border border-input bg-card px-2.5 sm:max-w-sm">
          <Search className="size-4 text-muted-foreground" />
          <input
            value={q}
            onChange={(e) => setQ(e.target.value)}
            placeholder="Search entries…"
            className="w-full bg-transparent py-1.5 text-sm outline-none"
          />
        </div>
        <Button variant="outline" size="sm" onClick={() => setImportOpen(true)} title="Import from KeePass (.kdbx)">
          <Download className="size-4" /> Import
        </Button>
        <Button size="sm" onClick={() => newEntry(folder !== ALL && folder !== UNGROUPED ? folder : undefined)}>
          <Plus className="size-4" /> New
        </Button>
      </div>

      <div className="flex min-h-0 flex-1">
        {/* Folder tree */}
        <div
          className="flex w-56 shrink-0 flex-col border-r border-border"
          onContextMenu={(e) => openMenu(e, { kind: "root" })}
        >
          <div className="flex-1 space-y-0.5 overflow-y-auto p-2">
            <button
              onClick={() => { setFolder(ALL); setQ(""); }}
              className={cn(
                "flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-sm transition-colors",
                folder === ALL ? "bg-primary/15 font-medium text-primary" : "text-muted-foreground hover:bg-accent hover:text-foreground"
              )}
            >
              <FolderKey className="size-4 shrink-0" />
              <span className="flex-1 truncate text-left">All Entries</span>
              <span className="text-xs tabular-nums opacity-70">{entries.length}</span>
            </button>
            {ungroupedCount > 0 && (
              <button
                onClick={() => { setFolder(UNGROUPED); setQ(""); }}
                onContextMenu={(e) => openMenu(e, { kind: "ungrouped" })}
                className={cn(
                  "flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-sm transition-colors",
                  folder === UNGROUPED ? "bg-primary/15 font-medium text-primary" : "text-muted-foreground hover:bg-accent hover:text-foreground"
                )}
              >
                <Folder className="size-4 shrink-0 opacity-60" />
                <span className="flex-1 truncate text-left">Ungrouped</span>
                <span className="text-xs tabular-nums opacity-70">{ungroupedCount}</span>
              </button>
            )}
            <div className="mt-1">{tree.map((n) => renderNode(n, 0))}</div>
          </div>
          <button
            onClick={() => newSubfolder()}
            className="flex items-center gap-2 border-t border-border px-3 py-2 text-xs text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <FolderPlus className="size-4" /> New folder
          </button>
        </div>

        {/* Table + detail */}
        <div className="flex min-w-0 flex-1 flex-col">
          <div className="min-h-0 flex-1 overflow-auto">
            {rows.length === 0 ? (
              <div className="flex h-full items-center justify-center text-sm text-muted-foreground">
                {entries.length === 0
                  ? "No entries yet — create one or import a .kdbx."
                  : q.trim()
                    ? `No matches for “${q.trim()}”.`
                    : "No entries here."}
              </div>
            ) : (
              <table className="w-full border-collapse text-sm">
                <thead className="sticky top-0 z-10 bg-card text-xs uppercase tracking-wider text-muted-foreground">
                  <tr className="border-b border-border">
                    <Th>Title</Th><Th>Username</Th><Th>URL</Th><Th>Notes</Th><Th>Modified</Th>
                  </tr>
                </thead>
                <tbody>
                  {rows.map((en) => (
                    <tr
                      key={en.id}
                      onClick={() => setSelId(en.id)}
                      className={cn(
                        "cursor-pointer border-b border-border/60",
                        selId === en.id ? "bg-primary/10" : "hover:bg-accent"
                      )}
                    >
                      <Td>
                        <span className="flex items-center gap-2">
                          <KeyRound className="size-4 shrink-0 text-primary" />
                          <span className="truncate font-medium">{en.title}</span>
                          {en.has_totp === 1 && <Timer className="size-3.5 shrink-0 text-muted-foreground" />}
                          {fileCounts[en.id] > 0 && (
                            <span className="flex shrink-0 items-center gap-0.5 text-xs tabular-nums text-muted-foreground" title="Attached files">
                              <Paperclip className="size-3.5" />{fileCounts[en.id]}
                            </span>
                          )}
                        </span>
                      </Td>
                      <Td muted>{en.username || "—"}</Td>
                      <Td muted>{en.url || "—"}</Td>
                      <Td muted>{(en.notes || "").split("\n")[0] || "—"}</Td>
                      <Td muted>{fmtDate(en.updated_at)}</Td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </div>

          {/* Detail pane */}
          <div
            ref={detailRef}
            className={cn("h-[44%] shrink-0 overflow-y-auto border-t border-border bg-card/40", dropOver && "ring-2 ring-inset ring-primary")}
          >
            {!sel ? (
              <div className="flex h-full items-center justify-center text-sm text-muted-foreground">
                Select an entry to see its details.
              </div>
            ) : (
              <div className="space-y-3 p-4">
                <div className="flex items-start justify-between">
                  <div className="flex items-center gap-3">
                    <span className="flex size-10 items-center justify-center rounded-xl bg-primary/15 text-primary">
                      <KeyRound className="size-5" />
                    </span>
                    <div>
                      <h2 className="font-semibold">{sel.title}</h2>
                      <p className="text-xs text-muted-foreground">{sel.folder?.trim() || "Ungrouped"}</p>
                    </div>
                  </div>
                  <div className="flex gap-1">
                    <Button variant="outline" size="sm" onClick={() => { setEditing(sel); setInitialFolder(undefined); setFormOpen(true); }}>
                      <Pencil className="size-4" /> Edit
                    </Button>
                    <Button variant="outline" size="icon" className="size-9" onClick={() => del(sel)}>
                      <Trash2 className="size-4" />
                    </Button>
                  </div>
                </div>

                <div className="grid gap-2 sm:grid-cols-2">
                  {sel.username && (
                    <Field label="Username">
                      <span className="flex-1 truncate font-mono">{sel.username}</span>
                      <IconBtn title="Copy" onClick={() => copyClearing(sel.username!)}><Copy className="size-4" /></IconBtn>
                    </Field>
                  )}
                  <Field label="Password">
                    <span className="flex-1 truncate font-mono">{pw === null ? "••••••••••••" : pw || "(empty)"}</span>
                    <IconBtn title={pw === null ? "Reveal" : "Hide"} onClick={reveal}>
                      {pw === null ? <Eye className="size-4" /> : <EyeOff className="size-4" />}
                    </IconBtn>
                    <IconBtn title="Copy (clears in 10s) · Ctrl+C" onClick={async () => { copyClearing(pw ?? (await api.entryPassword(sel.id)), CLIP_MS); copied("Password copied"); }}>
                      <Copy className="size-4" />
                    </IconBtn>
                  </Field>
                  {sel.url && (
                    <Field label="URL">
                      <span className="flex-1 truncate">{sel.url}</span>
                      <IconBtn title="Copy" onClick={() => copyClearing(sel.url!)}><Copy className="size-4" /></IconBtn>
                    </Field>
                  )}
                  {sel.has_totp === 1 && <Field label="2FA code"><TotpBadge id={sel.id} /></Field>}
                </div>

                <p className="text-[11px] text-muted-foreground">
                  <Kbd>Ctrl</Kbd>+<Kbd>C</Kbd> copy password · <Kbd>Ctrl</Kbd>+<Kbd>U</Kbd> copy URL · clipboard clears after 10s
                </p>

                {sel.tags && (
                  <div className="flex flex-wrap gap-1">
                    {sel.tags.split(",").map((t) => t.trim()).filter(Boolean).map((t) => (
                      <span key={t} className="rounded-full bg-muted px-2 py-0.5 text-xs">{t}</span>
                    ))}
                  </div>
                )}
                {linkedHost && (
                  <Field label="Linked host">
                    <span className="flex-1 truncate">{linkedHost.label} ({linkedHost.username}@{linkedHost.address})</span>
                    <Button size="sm" onClick={() => hostActions.open(linkedHost)}>
                      <Terminal className="size-4" /> Open SSH
                    </Button>
                  </Field>
                )}
                <EntryFiles
                  entry={sel}
                  dropArea={detailRef}
                  dropEnabled={!formOpen && !importOpen}
                  onDragOver={setDropOver}
                  onChanged={loadCounts}
                />
                {sel.notes && (
                  <div className="space-y-1">
                    <div className="text-xs text-muted-foreground">Notes</div>
                    <div className="whitespace-pre-wrap rounded-lg border border-border bg-card p-3 text-sm">{sel.notes}</div>
                  </div>
                )}
              </div>
            )}
          </div>
        </div>
      </div>

      {/* Context menu */}
      {menu && (
        <div
          className="fixed z-50 min-w-44 overflow-hidden rounded-lg border border-border bg-popover py-1 shadow-lg"
          style={{ left: Math.min(menu.x, window.innerWidth - 190), top: Math.min(menu.y, window.innerHeight - 130) }}
          onClick={(e) => e.stopPropagation()}
        >
          {menu.target.kind === "folder" && (
            <>
              <MenuItem icon={FilePlus} onClick={() => { setMenu(null); newEntry((menu.target as { path: string }).path); }}>
                New entry here
              </MenuItem>
              <MenuItem icon={FolderPlus} onClick={() => { setMenu(null); newSubfolder((menu.target as { path: string }).path); }}>
                New subfolder
              </MenuItem>
              <MenuItem icon={Pencil} onClick={() => { const p = (menu.target as { path: string }).path; setMenu(null); renameFolder(p); }}>
                Rename folder
              </MenuItem>
              <div className="my-1 h-px bg-border" />
              <MenuItem icon={Trash2} danger onClick={() => { const p = (menu.target as { path: string }).path; setMenu(null); deleteFolder(p); }}>
                Delete folder
              </MenuItem>
            </>
          )}
          {menu.target.kind === "root" && (
            <>
              <MenuItem icon={FilePlus} onClick={() => { setMenu(null); newEntry(undefined); }}>New entry</MenuItem>
              <MenuItem icon={FolderPlus} onClick={() => { setMenu(null); newSubfolder(); }}>New folder</MenuItem>
            </>
          )}
          {menu.target.kind === "ungrouped" && (
            <MenuItem icon={FilePlus} onClick={() => { setMenu(null); newEntry(undefined); }}>New entry</MenuItem>
          )}
        </div>
      )}

      {/* New folder / subfolder dialog */}
      <Dialog open={folderDialog !== null} onOpenChange={(o) => !o && setFolderDialog(null)}>
        <DialogContent className="gap-3 sm:max-w-sm">
          <DialogHeader>
            <DialogTitle>{folderDialog?.parent ? "New subfolder" : "New folder"}</DialogTitle>
          </DialogHeader>
          {folderDialog?.parent && (
            <p className="text-sm text-muted-foreground">
              Inside <span className="font-mono text-foreground">{folderDialog.parent}</span>
            </p>
          )}
          <Input
            autoFocus
            value={folderName}
            onChange={(e) => setFolderName(e.target.value)}
            onKeyDown={(e) => { if (e.key === "Enter") submitFolder(); }}
            placeholder="Folder name"
          />
          <DialogFooter>
            <Button variant="outline" onClick={() => setFolderDialog(null)}>Cancel</Button>
            <Button onClick={submitFolder} disabled={!folderName.trim()}>Create</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {clip && (() => {
        const remaining = Math.max(0, clip.endAt - Date.now());
        const pct = (remaining / CLIP_MS) * 100;
        const secs = Math.ceil(remaining / 1000);
        return (
          <div className="pointer-events-none fixed bottom-4 left-1/2 z-50 w-64 -translate-x-1/2 overflow-hidden rounded-lg border border-border bg-popover shadow-lg">
            <div className="flex items-center justify-between px-3 py-2 text-sm">
              <span>{clip.msg}</span>
              <span className="tabular-nums text-muted-foreground">clears in {secs}s</span>
            </div>
            <div className="h-1 w-full bg-muted">
              <div className="h-full bg-primary transition-[width] duration-100 ease-linear" style={{ width: `${pct}%` }} />
            </div>
          </div>
        );
      })()}

      <EntryForm open={formOpen} entry={editing} initialFolder={initialFolder} onOpenChange={setFormOpen} onSaved={refresh} />
      <ImportDialog open={importOpen} onOpenChange={setImportOpen} onImported={refresh} />
    </div>
  );
}

function Kbd({ children }: { children: React.ReactNode }) {
  return (
    <kbd className="rounded border border-border bg-muted px-1 py-px font-mono text-[10px] text-foreground">
      {children}
    </kbd>
  );
}

function MenuItem({
  icon: Icon, danger, onClick, children,
}: {
  icon: React.ComponentType<{ className?: string }>;
  danger?: boolean;
  onClick: () => void;
  children: React.ReactNode;
}) {
  return (
    <button
      onClick={onClick}
      className={cn(
        "flex w-full items-center gap-2.5 px-3 py-1.5 text-left text-sm hover:bg-accent",
        danger ? "text-destructive" : "text-foreground"
      )}
    >
      <Icon className="size-4 shrink-0" />
      {children}
    </button>
  );
}

function Th({ children }: { children: React.ReactNode }) {
  return <th className="px-3 py-2 text-left font-medium">{children}</th>;
}
function Td({ children, muted }: { children: React.ReactNode; muted?: boolean }) {
  return (
    <td className={cn("max-w-0 truncate px-3 py-2", muted && "text-muted-foreground")}>
      <div className="truncate">{children}</div>
    </td>
  );
}
function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="space-y-1">
      <div className="text-xs text-muted-foreground">{label}</div>
      <div className="flex items-center gap-2 rounded-lg border border-border bg-card px-3 py-2">{children}</div>
    </div>
  );
}
function IconBtn({ title, onClick, children }: { title: string; onClick?: () => void; children: React.ReactNode }) {
  return (
    <button title={title} onClick={onClick} className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground">
      {children}
    </button>
  );
}
