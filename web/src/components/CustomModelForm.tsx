import { useEffect, useMemo, useRef, useState } from "react"
import { DialogClose, DialogTitle } from "@ui-sdk/react/dialog"
import { Field, FieldDescription, FieldLabel } from "@ui-sdk/react/field"
import { Input } from "@ui-sdk/react/input"
import { Toggle } from "@ui-sdk/react/toggle"
import { ApiError, get, post, put } from "../api/client"
import type { DirectoryModel, ModelDetails, ModelRoute, ModelSourceChange, SourceModel, SourceState } from "../api/types"
import { ACCEPTS, addDetails, editBody, editedFields, formValues, modelName, parseContext, refusal, type Source, type Typed } from "../lib/modelSources"
import { sourcePath, useDirectory } from "../lib/useModelSource"
import { Icon } from "./Icon"
import { Button } from "./ui"

/** The longest model id the router takes. */
const ID_MAX = 256
const NAME_MAX = 128

/** What the form opens on: a model to edit, or an id to add with what models.dev said of it. */
export interface FormSeed {
  id: string
  edit?: SourceModel
  directory?: DirectoryModel
}

/**
 * One custom API model, added by hand or edited. It takes the list's place in the window. Whatever isn't typed is
 * filled from what is known of the id: details removed in this window, the API's own list, then models.dev.
 */
export function CustomModelForm({
  source,
  seed,
  models,
  removed,
  touch,
  onBusy,
  onState,
  onBack,
  onAdded,
  onEdited,
}: {
  source: Source
  seed: FormSeed
  /** The API's models as listed. */
  models: readonly SourceModel[]
  /** The details a model had when it was removed in this window. */
  removed: (id: string) => ModelDetails | undefined
  touch: boolean
  onBusy: (busy: boolean) => void
  /** The router said what state a refused model is in. */
  onState: (id: string, now: { state: SourceState; route?: string }) => void
  onBack: () => void
  onAdded: (model: SourceModel) => void
  onEdited: (id: string) => void
}) {
  const edit = seed.edit
  const [id, setId] = useState(seed.id)
  const [typed, setTyped] = useState<Typed>({})
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const titleRef = useRef<HTMLHeadingElement>(null)
  const idRef = useRef<HTMLInputElement>(null)
  const nameRef = useRef<HTMLInputElement>(null)
  // The list it replaces took the focus with it.
  useEffect(() => {
    const field = seed.id ? nameRef : idRef
    ;(touch ? titleRef : field).current?.focus()
  }, [seed.id, touch])

  const clean = id.trim()
  const spaced = /\s/.test(clean)
  const known = !!seed.directory && seed.directory.id === clean
  const lookup = useDirectory(source.id, edit || known || !clean || spaced ? null : { id: clean }, clean === seed.id ? 0 : 400)
  const facts = useMemo(
    () =>
      edit
        ? { listed: edit }
        : {
            removed: removed(clean),
            listed: models.find((m) => m.id === clean),
            directory: known ? seed.directory : lookup.answer?.models.find((m) => m.id === clean),
          },
    [edit, removed, clean, models, known, seed.directory, lookup.answer]
  )
  const values = formValues(typed, facts)
  const badContext = parseContext(values.context.value) === undefined
  const fields = edit ? editedFields(edit, typed) : null
  const ready = !!clean && !spaced && !badContext && (!fields || Object.keys(fields).length > 0)
  const type = (t: Typed) => {
    setTyped((s) => ({ ...s, ...t }))
    setError(null)
  }

  const save = async () => {
    if (!ready || busy) return
    setBusy(true)
    onBusy(true)
    setError(null)
    try {
      if (edit && fields) {
        const path = `/api/models/${encodeURIComponent(edit.id)}`
        // Read again now: tiers and aliases go back as they are, and a model removed since is not made anew.
        const route = await get<ModelRoute>(path).catch((e: unknown) => {
          if (e instanceof ApiError && e.status === 404) return null
          throw e
        })
        if (!route || route.model !== edit.id || route.source?.kind === "wildcard") throw new Error("No longer added")
        await put(path, editBody(route, fields))
        onEdited(edit.id)
      } else {
        const details = addDetails(clean, values, facts)
        const r = await post<ModelSourceChange>(`${sourcePath(source)}/add`, { model: clean, ...(details ? { details } : {}) })
        onAdded(r.model)
      }
    } catch (e) {
      const { reason, now } = refusal(e)
      if (now) onState(clean, now)
      setError(reason)
    } finally {
      setBusy(false)
      onBusy(false)
    }
  }

  return (
    <form
      className="am-form"
      onSubmit={(e) => {
        e.preventDefault()
        void save()
      }}
    >
      <div className="am-top">
        <div className="am-head">
          <DialogTitle ref={titleRef} tabIndex={-1}>
            {edit ? `Edit ${modelName(edit)}` : "Custom model"}
          </DialogTitle>
          <DialogClose className="btn btn-ghost btn-icon am-icon am-close" aria-label="Close" disabled={busy}>
            <Icon name="close" />
          </DialogClose>
        </div>
      </div>
      <div className="am-fields">
        <div className="form">
          <Field invalid={spaced}>
            <FieldLabel>Model ID</FieldLabel>
            <Input
              ref={idRef}
              className="mono"
              value={id}
              readOnly={!!edit}
              required
              onValueChange={(v) => {
                setId(v)
                setError(null)
              }}
              maxLength={ID_MAX}
              autoComplete="off"
              autoCapitalize="none"
              spellCheck={false}
              translate="no"
            />
            {spaced ? <FieldDescription>No spaces</FieldDescription> : null}
          </Field>
          <div className="form-row">
            <Field>
              <FieldLabel>Name</FieldLabel>
              <Input ref={nameRef} value={values.name.value} onValueChange={(v) => type({ name: v })} placeholder={clean} maxLength={NAME_MAX} autoComplete="off" spellCheck={false} />
            </Field>
            <Field invalid={badContext}>
              <FieldLabel>Context window</FieldLabel>
              <Input value={values.context.value} onValueChange={(v) => type({ context: v })} placeholder="200K" autoComplete="off" spellCheck={false} />
              {badContext ? <FieldDescription>Tokens, like 200K or 1M</FieldDescription> : null}
            </Field>
          </div>
          <div className="am-accepts">
            <span className="lbl" id="am-accepts-l">
              Accepts
            </span>
            <div className="pills" role="group" aria-labelledby="am-accepts-l">
              {ACCEPTS.map((a) => {
                const on = values.accepts.value.includes(a.value)
                return (
                  <Toggle
                    key={a.value}
                    pressed={on}
                    onPressedChange={(next) => type({ accepts: next ? [...values.accepts.value.filter((x) => x !== a.value), a.value] : values.accepts.value.filter((x) => x !== a.value) })}
                  >
                    {a.label}
                  </Toggle>
                )
              })}
            </div>
          </div>
          <Field>
            <FieldLabel>Efforts</FieldLabel>
            <Input className="mono" value={values.efforts.value} onValueChange={(v) => type({ efforts: v })} placeholder="low, medium, high…" autoComplete="off" autoCapitalize="none" spellCheck={false} />
          </Field>
          {error ? (
            <p className="inline-err" role="alert">
              {error}
            </p>
          ) : null}
        </div>
      </div>
      <div className="am-foot">
        <Button type="submit" className="btn btn-inv" disabled={!ready || busy} focusableWhenDisabled={busy}>
          {edit ? "Save" : "Add"}
        </Button>
        <Button className="btn btn-ghost" disabled={busy} onClick={onBack}>
          Back
        </Button>
      </div>
    </form>
  )
}
