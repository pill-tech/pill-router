import { useEffect, useRef, useState, type ReactNode } from "react"
import {
  AlertDialog,
  AlertDialogBackdrop,
  AlertDialogClose,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@ui-sdk/react/alert-dialog"
import { Button } from "@ui-sdk/react/button"
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogDescription, DialogTitle } from "@ui-sdk/react/dialog"
import { SegmentedControl, SegmentedControlItem } from "@ui-sdk/react/segmented-control"
import { Select, SelectContent, SelectItem, SelectItemIndicator, SelectLabel, SelectTrigger, SelectValue } from "@ui-sdk/react/select"
import { Switch, SwitchThumb } from "@ui-sdk/react/switch"
import { toast } from "@ui-sdk/react/toast"
import { errorMessage } from "../api/client"
import { clamp, clock } from "../lib/format"
import { Icon } from "./Icon"

export { Button }

export function notifyOk(title: string, description?: string) {
  toast(title, description ? { description } : undefined)
}

export function notifyError(e: unknown, title = "That didn't work") {
  toast.error(title, { description: errorMessage(e) })
}

export function notifyWarn(title: string, description?: string) {
  toast.warning(title, description ? { description } : undefined)
}

export function notifyInfo(title: string, description?: string) {
  toast.info(title, description ? { description } : undefined)
}

export async function run<T>(fn: () => Promise<T>, okTitle?: string): Promise<T | undefined> {
  try {
    const r = await fn()
    if (okTitle) notifyOk(okTitle)
    return r
  } catch (e) {
    notifyError(e)
    return undefined
  }
}

export function Bar({ value, low = false, label }: { value: number; low?: boolean; label?: string }) {
  const v = clamp(value)
  return (
    <div className={low ? "bar low" : "bar"} aria-hidden={label ? undefined : true} role={label ? "img" : undefined} aria-label={label}>
      <i style={{ width: `${v}%` }} />
    </div>
  )
}

export function Skel({ w, h = 14 }: { w: number | string; h?: number }) {
  return <span className="skel" style={{ width: typeof w === "number" ? `${w}px` : w, height: h }} aria-hidden="true" />
}

export function Loading({ label = "Loading" }: { label?: string }) {
  return (
    <div role="status" aria-label={label} className="rows">
      {[0, 1, 2].map((i) => (
        <div key={i} className="row" style={{ gridTemplateColumns: "minmax(0,1fr) 80px" }}>
          <Skel w={i === 1 ? "46%" : "62%"} />
          <Skel w={64} />
        </div>
      ))}
    </div>
  )
}

export function BlockError({ error, what, onRetry, updatedAt }: { error: unknown; what: string; onRetry: () => void; updatedAt?: Date | null }) {
  return (
    <div className="err" role="alert">
      <span className="dot" />
      <span className="msg">
        Couldn't load {what}. {errorMessage(error)}
        {updatedAt ? `. Last updated ${clock(updatedAt)}.` : ""}
      </span>
      <Button className="btn btn-sm" onClick={onRetry}>
        Retry
      </Button>
    </div>
  )
}

export function Empty({ children, action }: { children?: ReactNode; action?: ReactNode }) {
  return (
    <div className="empty">
      {children ? <span>{children}</span> : null}
      {action}
    </div>
  )
}

/** A quiet line when a refresh failed but the last good data is still on screen. */
export function ReloadNotice({
  resources,
}: {
  resources: Array<{ data: unknown; error: unknown; updatedAt: Date | null; reload: () => void }>
}) {
  const stale = resources.filter((r) => r.data !== undefined && r.error)
  if (stale.length === 0) return null
  const oldest = stale.reduce<Date | null>((a, r) => (r.updatedAt && (!a || r.updatedAt < a) ? r.updatedAt : a), null)
  return (
    <div className="stale" role="status">
      <span className="msg">
        Couldn't refresh{oldest ? `; showing ${clock(oldest)}` : ""}. {errorMessage(stale[0]!.error)}
      </span>
      <Button className="btn btn-sm btn-ghost" onClick={() => stale.forEach((r) => r.reload())}>
        Retry
      </Button>
    </div>
  )
}

export interface SegItem<T extends string> {
  value: T
  label: string
  disabled?: boolean
}

export function Seg<T extends string>({
  label,
  value,
  items,
  onChange,
  size,
  wrap,
  disabled,
}: {
  label: string
  value: T | null
  items: SegItem<T>[]
  onChange: (v: T) => void
  size?: "sm"
  /** On a phone, separate pills that wrap: for more or longer names than one row holds. */
  wrap?: boolean
  disabled?: boolean
}) {
  return (
    <SegmentedControl
      aria-label={label}
      className={[size, wrap ? "seg-wrap" : ""].filter(Boolean).join(" ") || undefined}
      value={value}
      disabled={disabled}
      onValueChange={(v) => {
        if (v) onChange(v as T)
      }}
    >
      {items.map((it) => (
        <SegmentedControlItem key={it.value} value={it.value} disabled={it.disabled}>
          {it.label}
        </SegmentedControlItem>
      ))}
    </SegmentedControl>
  )
}

export function SwitchRow({
  label,
  checked,
  onChange,
  disabled,
  agentConfirm,
  confirmOn,
  children,
}: {
  label: string
  checked: boolean
  onChange: (v: boolean) => void | Promise<unknown>
  disabled?: boolean
  /** Marks the switch `data-agent-confirm`, so an agent's step on it needs the person at the screen. */
  agentConfirm?: string
  /**
   * Asked before the switch goes on, never before it goes off. It stays off until `onConfirm` succeeds. The question
   * opens on Cancel, so a second press of the key that asked it is no yes.
   */
  confirmOn?: { title: string; description: ReactNode; confirmLabel: string; agentNote?: string; onConfirm: () => Promise<unknown> }
  children?: ReactNode
}) {
  const [asking, setAsking] = useState(false)
  const [error, setError] = useState<string | null>(null)
  return (
    <>
      <label className="switch-row">
        <Switch
          aria-label={label}
          checked={checked}
          disabled={disabled}
          data-agent-confirm={agentConfirm}
          onCheckedChange={(v) => {
            if (v && confirmOn) {
              setError(null)
              setAsking(true)
            } else void onChange(v)
          }}
        >
          <SwitchThumb />
        </Switch>
        {children ? <span aria-hidden="true">{children}</span> : <span aria-hidden="true">{label}</span>}
      </label>
      {confirmOn ? (
        <AlertDialog open={asking} onOpenChange={setAsking}>
          <AlertDialogBackdrop />
          <ConfirmContent {...confirmOn} startOnCancel error={error} setError={setError} />
        </AlertDialog>
      ) : null}
    </>
  )
}

export interface PickItem {
  value: string
  label: string
}

export function Pick({
  label,
  value,
  items,
  onChange,
  mono,
  size,
  showLabel = false,
  placeholder,
}: {
  label: string
  value: string | null
  items: PickItem[]
  onChange: (v: string) => void
  mono?: boolean
  size?: "sm"
  showLabel?: boolean
  placeholder?: string
}) {
  return (
    <Select
      items={items}
      value={value}
      placeholder={placeholder}
      onValueChange={(v) => {
        if (typeof v === "string") onChange(v)
      }}
    >
      <SelectLabel className={showLabel ? "lbl" : "sr-only"}>{label}</SelectLabel>
      <SelectTrigger className={[mono ? "mono" : "", size ?? ""].join(" ").trim() || undefined}>
        <SelectValue />
        <span className="chev">
          <Icon name="down" size="sm" />
        </span>
      </SelectTrigger>
      <SelectContent>
        {items.map((it) => (
          <SelectItem key={it.value} value={it.value} className={mono ? "mono" : undefined} translate={mono ? "no" : undefined}>
            {it.label}
            <SelectItemIndicator className="sel-check">
              <Icon name="check" size="sm" />
            </SelectItemIndicator>
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  )
}

/** What a confirmation asks, and its two answers. An error keeps it open and is shown in it. */
function ConfirmContent({
  title,
  description,
  confirmLabel,
  onConfirm,
  agentNote,
  startOnCancel,
  error,
  setError,
}: {
  title: string
  description?: ReactNode
  confirmLabel: string
  onConfirm: () => Promise<unknown>
  agentNote?: string
  /** Opens with the focus on Cancel instead of the first button. */
  startOnCancel?: boolean
  error: string | null
  setError: (e: string | null) => void
}) {
  const cancel = useRef<HTMLButtonElement>(null)
  return (
    <AlertDialogContent initialFocus={startOnCancel ? () => cancel.current : undefined}>
      <div className="dlg-head">
        <div>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          {description ? <AlertDialogDescription>{description}</AlertDialogDescription> : null}
        </div>
      </div>
      {error ? (
        <p className="inline-err" role="alert">
          {error}
        </p>
      ) : null}
      <div className="dlg-actions">
        <AlertDialogClose
          className="btn btn-inv"
          value="confirm"
          data-agent-confirm={agentNote ?? title}
          action={async () => {
            setError(null)
            try {
              await onConfirm()
            } catch (e) {
              setError(errorMessage(e))
              throw e
            }
          }}
        >
          {confirmLabel}
        </AlertDialogClose>
        <AlertDialogClose ref={cancel} className="btn btn-ghost">
          Cancel
        </AlertDialogClose>
      </div>
    </AlertDialogContent>
  )
}

export function Confirm({
  trigger,
  triggerClass = "btn btn-sm",
  title,
  description,
  confirmLabel,
  onConfirm,
  agentNote,
  disabled,
  triggerLabel,
}: {
  trigger: ReactNode
  triggerClass?: string
  disabled?: boolean
  /** Accessible name when several rows share the same visible trigger text. Starts with that text. */
  triggerLabel?: string
  title: string
  description?: ReactNode
  confirmLabel: string
  onConfirm: () => Promise<unknown>
  agentNote?: string
}) {
  const [error, setError] = useState<string | null>(null)
  if (disabled) {
    return (
      <Button className={triggerClass} aria-label={triggerLabel} disabled>
        {trigger}
      </Button>
    )
  }
  return (
    <AlertDialog onOpenChange={(open) => open && setError(null)}>
      <AlertDialogTrigger className={triggerClass} aria-label={triggerLabel}>
        {trigger}
      </AlertDialogTrigger>
      <AlertDialogBackdrop />
      <ConfirmContent {...{ title, description, confirmLabel, onConfirm, agentNote, error, setError }} />
    </AlertDialog>
  )
}

export function CopyButton({ text, label = "Copy", what }: { text: string; label?: string; what?: string }) {
  const [done, setDone] = useState(false)
  const reset = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  const live = useRef(true)
  useEffect(() => {
    live.current = true
    return () => {
      live.current = false
      clearTimeout(reset.current)
      reset.current = undefined
    }
  }, [])
  return (
    <Button
      className="btn btn-sm"
      aria-label={what ? `Copy ${what}` : label}
      onClick={async () => {
        try {
          await navigator.clipboard.writeText(text)
          // The clipboard write can settle after the button is gone.
          if (!live.current) return
          setDone(true)
          clearTimeout(reset.current)
          reset.current = setTimeout(() => {
            reset.current = undefined
            setDone(false)
          }, 1600)
        } catch {
          notifyError(new Error("Clipboard is blocked here; select the text and copy it"), "Couldn't copy")
        }
      }}
    >
      <Icon name={done ? "check" : "copy"} size="sm" />
      {done ? "Copied" : label}
    </Button>
  )
}

export function SecretOnce({ secret, title, onClose }: { secret: string | null; title: string; onClose: () => void }) {
  return (
    <Dialog
      open={secret !== null}
      dismissible={false}
      onOpenChange={(open) => {
        if (!open) onClose()
      }}
    >
      <DialogBackdrop />
      <DialogContent>
        <div className="dlg-head">
          <div>
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription>Shown once. Copy it now.</DialogDescription>
          </div>
        </div>
        <div className="code">
          <span data-testid="secret-once" data-agent-secret translate="no">{secret}</span>
          {secret ? <CopyButton text={secret} what="secret" /> : null}
        </div>
        <div className="dlg-actions">
          <DialogClose className="btn btn-inv">Done</DialogClose>
        </div>
      </DialogContent>
    </Dialog>
  )
}

export function Stamp({ at, loading }: { at: Date | null; loading?: boolean }) {
  if (!at) return null
  return (
    <span className="stamp" aria-live="polite">
      {loading ? "Updating…" : `Updated ${clock(at)}`}
    </span>
  )
}
