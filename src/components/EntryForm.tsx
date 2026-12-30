import { useEffect, useState } from "react";
import { RefreshCw, Eye, EyeOff, FilePlus, FolderPlus, X } from "lucide-react";
import { api, VaultEntry, VaultEntryInput } from "../lib/ipc";
import { generatePassword, strength } from "../lib/passwords";
import { useStore } from "../store";
import { attachPaths, baseName, LocalOnlyCheck, pickPaths } from "./EntryFiles";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { alertDialog } from "../lib/dialogs";
import { cn } from "@/lib/utils";

interface Props {
  open: boolean;
  entry?: VaultEntry | null;
  initialFolder?: string;
  onOpenChange: (o: boolean) => void;
  onSaved: () => void;
}

const NONE = "__none__";
const BARS = ["bg-destructive", "bg-destructive", "bg-orange-500", "bg-yellow-500", "bg-primary"];

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="space-y-1">
      <label className="text-xs text-muted-foreground">{label}</label>
      {children}
    </div>
  );
}

export function EntryForm({ open, entry, initialFolder, onOpenChange, onSaved }: Props) {
  const hosts = useStore((s) => s.hosts);
  const [title, setTitle] = useState("");
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [url, setUrl] = useState("");
  const [notes, setNotes] = useState("");
  const [tags, setTags] = useState("");
  const [folder, setFolder] = useState("");
  const [totp, setTotp] = useState("");
  const [linked, setLinked] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [showPw, setShowPw] = useState(false);
  // File thêm khi lưu. File đã có của entry được quản lý ở khung chi tiết.
  const [pending, setPending] = useState<string[]>([]);
  const [localOnly, setLocalOnly] = useState(false);
  // Entry đã tạo nhưng gắn file lỗi → bấm Save lần nữa thì sửa entry đó, không tạo thêm.
  const [savedId, setSavedId] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    setTitle(entry?.title ?? "");
    setUsername(entry?.username ?? "");
    setPassword("");
    setUrl(entry?.url ?? "");
    setNotes(entry?.notes ?? "");
    setTags(entry?.tags ?? "");
    setFolder(entry?.folder ?? initialFolder ?? "");
    setTotp("");
    setLinked(entry?.linked_host_id ?? null);
    setError(null);
    setShowPw(false);
    setPending([]);
    setLocalOnly(false);
    setSavedId(null);
  }, [open, entry, initialFolder]);

  const st = strength(password);

  async function addPending(directory: boolean) {
    const picked = await pickPaths(directory);
    setPending((p) => [...new Set([...p, ...picked])]);
  }

  async function save() {
    if (!title.trim()) return setError("Title is required.");
    setSaving(true);
    setError(null);
    const input: VaultEntryInput = {
      id: entry?.id ?? savedId,
      title: title.trim(),
      username: username.trim() || null,
      url: url.trim() || null,
      notes: notes.trim() || null,
      tags: tags.trim() || null,
      folder: folder.trim() || null,
      linked_host_id: linked,
      password: password || null,
      totp_secret: totp.trim() || null,
    };
    try {
      const saved = await api.upsertEntry(input);
      setSavedId(saved.id);
      onSaved();
      if (pending.length) {
        const msg = await attachPaths(saved.id, pending, localOnly);
        if (msg === null) return;
        onSaved();
        if (msg.includes("Skipped")) await alertDialog({ title: "Some files were skipped", message: msg });
      }
      onOpenChange(false);
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] gap-3 overflow-y-auto sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{entry ? "Edit entry" : "New entry"}</DialogTitle>
        </DialogHeader>

        <Field label="Title">
          <Input value={title} onChange={(e) => setTitle(e.target.value)} placeholder="GitHub, AWS, …" />
        </Field>
        <Field label="Username / email">
          <Input value={username} onChange={(e) => setUsername(e.target.value)} />
        </Field>

        <Field label="Password">
          <div className="flex gap-2">
            <Input
              type={showPw ? "text" : "password"}
              className="font-mono"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              placeholder={entry ? "(leave blank to keep current)" : ""}
            />
            <Button
              type="button"
              variant="outline"
              title={showPw ? "Hide password" : "Show password"}
              onClick={() => setShowPw((v) => !v)}
            >
              {showPw ? <EyeOff className="size-4" /> : <Eye className="size-4" />}
            </Button>
            <Button
              type="button"
              variant="outline"
              title="Generate a strong password"
              onClick={() =>
                setPassword(generatePassword({ length: 16, upper: true, lower: true, digits: true, symbols: true }))
              }
            >
              <RefreshCw className="size-4" />
            </Button>
          </div>
          {password && (
            <div className="flex items-center gap-2 pt-1">
              <div className="h-1 flex-1 overflow-hidden rounded-full bg-muted">
                <div className={cn("h-full transition-all", BARS[st.score])} style={{ width: `${(st.score + 1) * 20}%` }} />
              </div>
              <span className="w-16 text-right text-[11px] text-muted-foreground">{st.label}</span>
            </div>
          )}
        </Field>

        <div className="flex gap-3">
          <div className="flex-1 space-y-1">
            <label className="text-xs text-muted-foreground">Folder</label>
            <Input value={folder} onChange={(e) => setFolder(e.target.value)} placeholder="Work" />
          </div>
          <div className="flex-1 space-y-1">
            <label className="text-xs text-muted-foreground">Tags (comma-separated)</label>
            <Input value={tags} onChange={(e) => setTags(e.target.value)} placeholder="db, prod" />
          </div>
        </div>

        <Field label="URL">
          <Input value={url} onChange={(e) => setUrl(e.target.value)} placeholder="https://…" />
        </Field>

        <Field label="TOTP secret (base32, for 2FA codes)">
          <Input
            className="font-mono"
            value={totp}
            onChange={(e) => setTotp(e.target.value)}
            placeholder={entry?.has_totp ? "(TOTP set — leave blank to keep)" : "JBSWY3DPEHPK3PXP"}
          />
        </Field>

        <Field label="Link to SSH host">
          <Select value={linked ?? NONE} onValueChange={(v) => setLinked(v === NONE ? null : v)}>
            <SelectTrigger className="w-full"><SelectValue /></SelectTrigger>
            <SelectContent>
              <SelectItem value={NONE}>(none)</SelectItem>
              {hosts.map((h) => (
                <SelectItem key={h.id} value={h.id}>
                  {h.label} ({h.username}@{h.address})
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </Field>

        <Field label="Notes">
          <Textarea rows={2} value={notes} onChange={(e) => setNotes(e.target.value)} />
        </Field>

        <Field label={entry ? "Add files" : "Files (keys, certificates, …)"}>
          {pending.length > 0 && (
            <ul className="divide-y divide-border/60 rounded-md border border-border">
              {pending.map((p) => (
                <li key={p} className="flex items-center gap-2 px-2.5 py-1 text-sm">
                  <span className="min-w-0 flex-1 truncate font-mono text-xs" title={p}>{baseName(p)}</span>
                  <button type="button" aria-label={`Remove ${baseName(p)}`} className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground" onClick={() => setPending((l) => l.filter((x) => x !== p))}>
                    <X className="size-3.5" />
                  </button>
                </li>
              ))}
            </ul>
          )}
          <div className="flex items-center gap-2">
            <Button type="button" variant="outline" size="sm" onClick={() => addPending(false)}><FilePlus className="size-4" /> Add files</Button>
            <Button type="button" variant="outline" size="sm" onClick={() => addPending(true)}><FolderPlus className="size-4" /> Add folder</Button>
            {pending.length > 0 && <LocalOnlyCheck checked={localOnly} onChange={setLocalOnly} />}
          </div>
        </Field>

        {error && <p className="text-sm text-destructive">{error}</p>}

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>Cancel</Button>
          <Button onClick={save} disabled={saving || !title.trim()}>{saving ? "Saving…" : "Save"}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
