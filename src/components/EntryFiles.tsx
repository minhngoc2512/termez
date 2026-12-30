import { RefObject, useCallback, useEffect, useRef, useState } from "react";
import {
  CloudOff, Copy, Download, Eye, File as FileIcon, FilePlus, FolderDown, FolderPlus, Loader2, MoreHorizontal, RefreshCw, Trash2, Cloud,
} from "lucide-react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { api, EntryFile, VaultEntry } from "../lib/ipc";
import { copyClearing } from "../lib/passwords";
import { confirmDialog } from "../lib/dialogs";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import {
  DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { cn } from "@/lib/utils";

export const baseName = (p: string) => p.split(/[/\\]/).filter(Boolean).pop() ?? p;

export function fmtSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

export async function pickPaths(directory: boolean): Promise<string[]> {
  const r = await openDialog({ directory, multiple: true, title: directory ? "Add folder" : "Add files" });
  return r ? (Array.isArray(r) ? r : [r]) : [];
}

/** Thêm file vào entry; trùng tên thì hỏi trước khi thay. Trả về thông báo (null = người dùng huỷ). */
export async function attachPaths(entryId: string, paths: string[], localOnly: boolean): Promise<string | null> {
  let r = await api.entryFilesAdd(entryId, paths, localOnly, false);
  if (r.conflicts.length > 0) {
    const names = r.conflicts.slice(0, 5).join(", ") + (r.conflicts.length > 5 ? ` and ${r.conflicts.length - 5} more` : "");
    const ok = await confirmDialog({
      title: "Replace existing files?",
      message: `This entry already has: ${names}. Replace with the new version? The old content will be deleted from this device.`,
      confirmText: "Replace",
      danger: true,
    });
    if (!ok) return null;
    r = await api.entryFilesAdd(entryId, paths, localOnly, true);
  }
  const added = `Added ${r.added} file${r.added === 1 ? "" : "s"}.`;
  return r.skipped.length ? `${added} Skipped: ${r.skipped.join(", ")}.` : added;
}

/** Chọn TRƯỚC khi thêm: auto-sync chạy sau vài giây, thêm xong mới chọn thì file đã lên cloud. */
export function LocalOnlyCheck({ checked, onChange }: { checked: boolean; onChange: (v: boolean) => void }) {
  return (
    <label className="flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground" title="New files are never uploaded to cloud sync">
      <Checkbox checked={checked} onCheckedChange={(v) => onChange(v === true)} />
      Don't sync new files
    </label>
  );
}

interface Props {
  entry: VaultEntry;
  /** Vùng nhận file kéo thả (cả khung chi tiết: mục Files có thể đang cuộn khuất). */
  dropArea: RefObject<HTMLDivElement | null>;
  dropEnabled: boolean;
  onDragOver: (over: boolean) => void;
  onChanged: () => void;
}

export function EntryFiles({ entry, dropArea, dropEnabled, onDragOver, onChanged }: Props) {
  const [files, setFiles] = useState<EntryFile[]>([]);
  const [busy, setBusy] = useState(false);
  const [localOnly, setLocalOnly] = useState(false);
  const [note, setNote] = useState<{ text: string; err?: boolean } | null>(null);
  const [view, setView] = useState<{ file: EntryFile; text: string | null } | null>(null);
  const current = useRef(entry.id);
  current.current = entry.id;

  const load = useCallback(async () => {
    const list = await api.entryFiles(entry.id).catch(() => []);
    if (current.current === entry.id) setFiles(list);
  }, [entry]);
  // `entry` là object mới sau mỗi lần store làm mới (vd vừa đồng bộ xong) → nạp lại danh sách.
  useEffect(() => { load(); }, [load]);
  useEffect(() => { setFiles([]); setNote(null); setLocalOnly(false); setView(null); }, [entry.id]);

  async function run(fn: () => Promise<string | null | void>) {
    const id = entry.id;
    setBusy(true);
    setNote(null);
    try {
      const text = await fn();
      if (text && current.current === id) setNote({ text });
    } catch (e) {
      if (current.current === id) setNote({ text: String(e), err: true });
    } finally {
      setBusy(false);
      await load();
      onChanged();
    }
  }

  const add = (paths: string[]) => {
    if (paths.length) run(() => attachPaths(entry.id, paths, localOnly));
  };

  // Kéo thả từ hệ điều hành: chỉ nhận khi thả vào khung chi tiết.
  const dropRef = useRef<(paths: string[]) => void>(() => {});
  dropRef.current = add;
  useEffect(() => {
    if (!dropEnabled) return;
    const inside = (p: { x: number; y: number }) => {
      const r = dropArea.current?.getBoundingClientRect();
      const x = p.x / devicePixelRatio, y = p.y / devicePixelRatio;
      return !!r && x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
    };
    let un: Promise<() => void> | undefined;
    try {
      un = getCurrentWebview().onDragDropEvent((e) => {
        if (e.payload.type === "over") onDragOver(inside(e.payload.position));
        else if (e.payload.type === "leave") onDragOver(false);
        else if (e.payload.type === "drop") {
          onDragOver(false);
          if (inside(e.payload.position)) dropRef.current(e.payload.paths);
        }
      });
    } catch { /* ngoài Electron/Tauri */ }
    return () => { onDragOver(false); un?.then((f) => f()).catch(() => {}); };
  }, [dropEnabled, dropArea, onDragOver]);

  const show = (f: EntryFile) =>
    run(async () => { setView({ file: f, text: await api.entryFileText(f.id) }); });
  const copy = (f: EntryFile) =>
    run(async () => {
      const text = await api.entryFileText(f.id);
      if (text === null) throw `"${baseName(f.path)}" is not a text file. Save it instead.`;
      copyClearing(text, 10000);
      return "Copied. The clipboard clears in 10 seconds.";
    });
  const save = (f: EntryFile) =>
    run(async () => {
      const dest = await saveDialog({ title: "Save file", defaultPath: baseName(f.path) });
      if (!dest) return null;
      await api.entryFileSave(f.id, dest);
      return `Saved to ${dest}`;
    });
  const saveAll = () =>
    run(async () => {
      const dir = await openDialog({ directory: true, title: "Save all files to…" });
      if (!dir || Array.isArray(dir)) return null;
      return `Saved to ${await api.entryFilesSaveAll(entry.id, dir)}`;
    });
  const replace = (f: EntryFile) =>
    run(async () => {
      const src = await openDialog({ title: `Replace ${baseName(f.path)}` });
      if (!src || Array.isArray(src)) return null;
      await api.entryFileReplace(f.id, src);
      return `Replaced ${baseName(f.path)}.`;
    });
  const remove = (f: EntryFile) =>
    run(async () => {
      const where = f.local_only ? "It exists only on this device and cannot be recovered." : "It will also be removed from your other devices.";
      if (!(await confirmDialog({ title: "Delete file", message: `Delete "${f.path}"? ${where}`, confirmText: "Delete", danger: true }))) return null;
      await api.entryFileDelete(f.id);
    });
  const toggleLocal = (f: EntryFile) =>
    run(async () => {
      if (!f.local_only) {
        const ok = await confirmDialog({
          title: "Keep on this device only?",
          message:
            `"${f.path}" will be removed from your other devices at the next sync. If it was already synced, an encrypted copy stays in the ` +
            "GitHub repo history — replace the key itself if that matters.",
          confirmText: "Keep here only",
        });
        if (!ok) return null;
      }
      await api.entryFileSetLocal(f.id, !f.local_only);
    });

  const total = files.reduce((n, f) => n + f.size, 0);

  return (
    <div className="space-y-1.5">
      <div className="flex items-center gap-1">
        <div className="flex-1 text-xs text-muted-foreground">
          Files{files.length > 0 && ` · ${files.length} · ${fmtSize(total)}`}
        </div>
        {busy && <Loader2 className="size-4 animate-spin text-muted-foreground" />}
        <LocalOnlyCheck checked={localOnly} onChange={setLocalOnly} />
        {files.length > 1 && (
          <Button variant="ghost" size="sm" className="h-7 px-2 text-xs" disabled={busy} onClick={saveAll}>
            <FolderDown className="size-3.5" /> Save all
          </Button>
        )}
        <Button variant="ghost" size="sm" className="h-7 px-2 text-xs" disabled={busy} onClick={async () => add(await pickPaths(false))}>
          <FilePlus className="size-3.5" /> Add files
        </Button>
        <Button variant="ghost" size="sm" className="h-7 px-2 text-xs" disabled={busy} onClick={async () => add(await pickPaths(true))}>
          <FolderPlus className="size-3.5" /> Add folder
        </Button>
      </div>

      {note && <p className={cn("selectable break-words text-xs", note.err ? "text-destructive" : "text-muted-foreground")}>{note.text}</p>}

      {files.length === 0 ? (
        <div className="rounded-lg border border-dashed border-border px-3 py-3 text-center text-xs text-muted-foreground">
          Drop private keys, certificates or a whole folder here. Files are stored encrypted.
        </div>
      ) : (
        <ul className="divide-y divide-border/60 rounded-lg border border-border bg-card">
          {files.map((f) => {
            const cut = f.path.lastIndexOf("/") + 1;
            return (
              <li key={f.id} className="flex items-center gap-2 px-3 py-1.5 text-sm">
                <FileIcon className="size-4 shrink-0 text-muted-foreground" />
                <button className="min-w-0 flex-1 truncate text-left font-mono text-[13px] hover:text-primary" title={f.path} onClick={() => show(f)} disabled={busy}>
                  <span className="text-muted-foreground">{f.path.slice(0, cut)}</span>
                  {f.path.slice(cut)}
                </button>
                {f.local_only && (
                  <span className="flex shrink-0 items-center gap-1 rounded-full bg-muted px-2 py-0.5 text-[11px] text-muted-foreground" title="Never uploaded to cloud sync">
                    <CloudOff className="size-3" /> This device only
                  </span>
                )}
                {!f.available && (
                  <span className="shrink-0 text-[11px] text-muted-foreground" title="Downloaded from cloud sync when you open it">not downloaded</span>
                )}
                <span className="w-16 shrink-0 text-right text-xs tabular-nums text-muted-foreground">{fmtSize(f.size)}</span>
                <button title="Save to disk" aria-label={`Save ${f.path}`} disabled={busy} onClick={() => save(f)} className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground">
                  <Download className="size-4" />
                </button>
                <DropdownMenu>
                  <DropdownMenuTrigger asChild>
                    <button title="More" aria-label={`More actions for ${f.path}`} disabled={busy} className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground">
                      <MoreHorizontal className="size-4" />
                    </button>
                  </DropdownMenuTrigger>
                  <DropdownMenuContent align="end">
                    <DropdownMenuItem onSelect={() => show(f)}><Eye className="size-4" /> View</DropdownMenuItem>
                    <DropdownMenuItem onSelect={() => copy(f)}><Copy className="size-4" /> Copy content</DropdownMenuItem>
                    <DropdownMenuItem onSelect={() => replace(f)}><RefreshCw className="size-4" /> Replace…</DropdownMenuItem>
                    <DropdownMenuItem onSelect={() => toggleLocal(f)}>
                      {f.local_only ? <><Cloud className="size-4" /> Include in cloud sync</> : <><CloudOff className="size-4" /> Keep on this device only</>}
                    </DropdownMenuItem>
                    <DropdownMenuSeparator />
                    <DropdownMenuItem className="text-destructive focus:text-destructive" onSelect={() => remove(f)}><Trash2 className="size-4" /> Delete</DropdownMenuItem>
                  </DropdownMenuContent>
                </DropdownMenu>
              </li>
            );
          })}
        </ul>
      )}

      <Dialog open={view !== null} onOpenChange={(o) => !o && setView(null)}>
        <DialogContent className="gap-3 sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle className="truncate pr-6 font-mono text-sm">{view?.file.path}</DialogTitle>
          </DialogHeader>
          {view?.text == null ? (
            <p className="text-sm text-muted-foreground">This is a binary file, so it can't be shown as text. Save it to use it.</p>
          ) : (
            <pre className="selectable max-h-[60vh] overflow-auto whitespace-pre-wrap break-all rounded-lg border border-border bg-background p-3 font-mono text-xs">
              {view.text || "(empty file)"}
            </pre>
          )}
          <DialogFooter>
            {view?.text != null && (
              <Button variant="outline" onClick={() => { const f = view.file; setView(null); copy(f); }}><Copy className="size-4" /> Copy</Button>
            )}
            <Button onClick={() => { const f = view!.file; setView(null); save(f); }}><Download className="size-4" /> Save</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
