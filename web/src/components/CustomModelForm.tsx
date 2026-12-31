import { useEffect, useMemo, useRef, useState } from "react"
import { DialogClose, DialogTitle } from "@ui-sdk/react/dialog"
import { Field, FieldDescription, FieldLabel } from "@ui-sdk/react/field"
import { Input } from "@ui-sdk/react/input"
import { Toggle } from "@ui-sdk/react/toggle"
import { ApiError, get, post, put } from "../api/client"
import type { DirectoryModel, ModelDetails, ModelRoute, ModelSourceChange, SourceModel, SourceState } from "../api/types"
import { ACCEPTS, addDetails, editBody, editedFields, formValues, modelName, parseContext, refusal, routedModel, type Source, type Typed } from "../lib/modelSources"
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
  /** The row `Edit` was pressed in, by key: `Back` returns to it. */
  row?: string
  directory?: DirectoryModel
}

/** The model was removed since: reading it again can't help. */
class NoLongerAdded extends Error {
  constructor() {
    super("No longer added")
  }
}

/** The route of an added model as saved now. One removed since is refused, so an edit never makes it anew. */
async function addedRoute(id: string, signal?: AbortSignal): Promise<ModelRoute> {
  const route = await get<ModelRoute>(`/api/models/${encodeURIComponent(id)}`, { signal }).catch((e: unknown) => {
    if (e instanceof ApiError && e.status === 404) return null
    throw e
  })
  if (!route || route.model !== id || route.source?.kind === "wildcard") throw new NoLongerAdded()
  return route
}

/**
 * One custom API model, added by hand or edited. It takes the list's place in the window. Whatever isn't typed is
 * filled from what is known of the id: details removed in this window, the API's own list, then models.dev. An edit is
 * filled from the model's route alone.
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

  // What the route has of its own; until it is read there is nothing to edit.
  const [saved, setSaved] = useState<SourceModel | null>(null)
  const [tries, setTries] = useState(0)
  const [gone, setGone] = useState(false)
  useEffect(() => {
    if (!edit) return
    const ctl = new AbortController()
    addedRoute(edit.id, ctl.signal).then(
      (route) => {
        if (!ctl.signal.aborted) setSaved(routedModel(edit, route))
      },
      (e: unknown) => {
        if (ctl.signal.aborted) return
        setGone(e instanceof NoLongerAdded)
        setError(refusal(e).reason)
      }
    )
    return () => ctl.abort()
  }, [edit, tries])
  const reading = !!edit && !saved

  const clean = id.trim()
  const spaced = /\s/.test(clean)
  const known = !!seed.directory && seed.directory.id === clean
  const lookup = useDirectory(source.id, edit || known || !clean || spaced ? null : { id: clean }, clean === seed.id ? 0 : 400)
  const facts = useMemo(
    () =>
      edit
        ? { listed: saved ?? undefined }
        : {
            removed: removed(clean),
            listed: models.find((m) => m.id === clean),
            directory: known ? seed.directory : lookup.answer?.models.find((m) => m.id === clean),
          },
    [edit, saved, removed, clean, models, known, seed.directory, lookup.answer]
  )
  const values = formValues(typed, facts)
  const badContext = parseContext(values.context.value) === undefined
  const fields = saved ? editedFields(saved, typed) : null
  const ready = !reading && !!clean && !spaced && !badContext && (!fields || Object.keys(fields).length > 0)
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
        // Read again now: tiers and aliases go back as they are.
        const route = await addedRoute(edit.id)
        await put(`/api/models/${encodeURIComponent(edit.id)}`, editBody(route, fields))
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
      <div className="am-fields" aria-busy={reading && !error ? true : undefined} data-reading={reading ? "" : undefined}>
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
              <Input ref={nameRef} readOnly={reading} value={values.name.value} onValueChange={(v) => type({ name: v })} placeholder={clean} maxLength={NAME_MAX} autoComplete="off" spellCheck={false} />
            </Field>
            <Field invalid={badContext}>
              <FieldLabel>Context window</FieldLabel>
              <Input readOnly={reading} value={values.context.value} onValueChange={(v) => type({ context: v })} placeholder="200K" autoComplete="off" spellCheck={false} />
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
                    pressed={!reading && on}
                    disabled={reading}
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
            <Input className="mono" readOnly={reading} value={values.efforts.value} onValueChange={(v) => type({ efforts: v })} placeholder="low, medium, high…" autoComplete="off" autoCapitalize="none" spellCheck={false} />
          </Field>
        </div>
      </div>
      <div className="am-foot">
        {error ? (
          <p className="inline-err" role="alert">
            {error}
            {reading && !gone ? (
              <>
                {" "}
                <Button
                  className="am-retry"
                  onClick={() => {
                    setError(null)
                    setTries((n) => n + 1)
                    // The button goes while the route is read; the form keeps the focus.
                    ;(touch ? titleRef : nameRef).current?.focus()
                  }}
                >
                  Try again
                </Button>
              </>
            ) : null}
          </p>
        ) : null}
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
