import { ApiError, errorMessage } from "../api/client"
import type {
  Account,
  ApiProvider,
  CatalogRefreshSummary,
  DirectoryModel,
  DiscoveredSourceKind,
  Modality,
  ModelDetails,
  ModelRoute,
  ModelRouteSetBody,
  Provider,
  SourceModel,
  SourceState,
} from "../api/types"
import { planName } from "../components/Capacity"
import { splitList } from "./catalog"
import { PROVIDERS, providerName } from "./format"

// ---------------------------------------------------------------- sources

/** One entry of the provider menu: a subscription provider (all its enabled accounts) or one custom API. */
export interface Source {
  kind: DiscoveredSourceKind
  id: string
  key: string
  name: string
  tag: "Plan" | "API"
  /** The saved API, for `api_provider`. */
  api?: ApiProvider
  /** The enabled accounts' ids, for `subscription`. */
  accounts?: string[]
}

export const sourceKey = (kind: DiscoveredSourceKind, id: string) => `${kind}:${id}`

/** What each subscription is sold as. */
const BRAND: Record<Provider, string> = { claude_code: "Claude", codex: "ChatGPT", antigravity: "Antigravity", muse: "Muse", grok: "Grok" }

/** `ChatGPT Plus` when every enabled account has that plan (`SuperGrok` names its brand itself), else `ChatGPT subscription`. */
export function subscriptionName(provider: Provider, accounts: readonly Account[]): string {
  const brand = Object.hasOwn(BRAND, provider) ? BRAND[provider] : (providerName[provider] ?? provider)
  const plans = new Set(accounts.map((a) => (planName(a.plan_tier, a.plan_tier_pending === true) === "Pending" ? "" : planName(a.plan_tier))))
  const [plan] = plans
  if (plans.size !== 1 || !plan || plan.toLowerCase() === "unknown") return `${brand} subscription`
  return plan.toLowerCase().includes(brand.toLowerCase()) ? plan : `${brand} ${plan}`
}

/** Where models can be added from: subscriptions with an enabled account, then enabled custom APIs. */
export function sourcesOf(accounts: readonly Account[], providers: readonly ApiProvider[]): Source[] {
  const on = accounts.filter((a) => a.enabled)
  const known = [...PROVIDERS, ...on.map((a) => a.provider)]
  const subscriptions = [...new Set(known)].flatMap((p): Source[] => {
    const mine = on.filter((a) => a.provider === p)
    if (mine.length === 0) return []
    return [{ kind: "subscription", id: p, key: sourceKey("subscription", p), name: subscriptionName(p, mine), tag: "Plan", accounts: mine.map((a) => a.id) }]
  })
  const apis = providers
    .filter((p) => p.enabled)
    .map((p): Source => ({ kind: "api_provider", id: p.id, key: sourceKey("api_provider", p.id), name: p.name || p.id, tag: "API", api: p }))
  return [...subscriptions, ...apis]
}

const LAST_KEY = "pill-router-add-models-source"

/** The provider Add models opens on next: the one just added, or the last one used there. */
export function rememberSource(key: string) {
  try {
    localStorage.setItem(LAST_KEY, key)
  } catch {
    /* storage can be unavailable in private windows */
  }
}

export function lastSource(): string | null {
  try {
    return localStorage.getItem(LAST_KEY)
  } catch {
    return null
  }
}

/** Models approved by the owner, by id and in this order: shown first for a custom API, and only those it lists. */
export const SUGGESTED_MODELS: readonly string[] = [
  "z-ai/glm-5.4",
  "moonshotai/kimi-k3.1-pro",
  "qwen/qwen4-max",
  "minimax/minimax-m4",
  "deepseek/deepseek-v4.1-flash-1214",
]

// ---------------------------------------------------------------- words

/** Models whose id or name holds every word of `query`, ignoring case. A blank query keeps them all. */
export function filterModels<T extends { id: string; display_name?: string }>(models: readonly T[], query: string): T[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean)
  if (words.length === 0) return [...models]
  return models.filter((m) => {
    const hay = `${m.id} ${m.display_name ?? ""}`.toLowerCase()
    return words.every((w) => hay.includes(w))
  })
}

export const modelName = (m: { id: string; display_name?: string }) => m.display_name || m.id

/** The router's message as a line of text: no code marks, and a capital unless it starts with a model's name. */
export function plainReason(message: string): string {
  const text = message.replace(/`/g, "").trim()
  return message.trim().startsWith("`") ? text : text.charAt(0).toUpperCase() + text.slice(1)
}

/** Why a list couldn't be read, in a few plain words. */
export function listReason(message: string | undefined): string {
  const m = (message ?? "").toLowerCase()
  if (!m) return ""
  if (m.includes("discovery is off")) return "Model discovery is off"
  if (m.includes("credential was rejected")) return "Key rejected"
  if (m.includes("timed out")) return "Timed out"
  if (m.includes("could not connect")) return "Couldn't connect"
  const http = /\bhttp (\d{3})\b/.exec(m)
  if (http) return `HTTP ${http[1]}`
  return plainReason(message!)
}

/** Why a refresh got nothing new for a subscription: every account of it that was asked failed. */
export function refreshProblem(sum: CatalogRefreshSummary, accounts: readonly string[]): string | null {
  if (!sum.enabled) return "Model discovery is off"
  if (sum.refreshed_sources.some((s) => accounts.includes(s.source_id))) return null
  const failed = sum.errors.find((e) => accounts.includes(e.source_id))
  return failed ? listReason(failed.message) : null
}

const STATES: readonly unknown[] = ["added", "available", "elsewhere"] satisfies SourceState[]

/** A refused add or remove: why, and the state the router says the model is in now, when it says. */
export function refusal(e: unknown): { reason: string; now?: { state: SourceState; route?: string } } {
  const reason = plainReason(errorMessage(e))
  if (!(e instanceof ApiError) || e.status !== 409 || !STATES.includes(e.info.state)) return { reason }
  const route = typeof e.info.route === "string" ? e.info.route : undefined
  return { reason, now: { state: e.info.state as SourceState, ...(route ? { route } : {}) } }
}

// ---------------------------------------------------------------- context window

const MAX_CONTEXT = 100_000_000

/** `200K`, `1M`, `1.05M`, `131072` or `131,072` in tokens; null when blank, undefined when it isn't a size. */
export function parseContext(text: string): number | null | undefined {
  const t = text.trim()
  if (!t) return null
  const m = /^(\d{1,3}(?:,\d{3})+|\d+)(\.\d+)?\s*([km])?$/i.exec(t)
  if (!m) return undefined
  const unit = m[3]?.toLowerCase()
  const n = Number(m[1]!.replace(/,/g, "") + (m[2] ?? "")) * (unit === "m" ? 1_000_000 : unit === "k" ? 1_000 : 1)
  const whole = Math.round(n)
  return Math.abs(n - whole) < 1e-6 && whole >= 1 && whole <= MAX_CONTEXT ? whole : undefined
}

/** The same size as `parseContext` reads back, never rounded: `1M`, `1.05M`, `200K`, `131,072`. */
export function formatContext(n: number): string {
  if (n >= 1_000_000 && n % 10_000 === 0) return `${n / 1_000_000}M`
  if (n >= 1_000 && n % 1_000 === 0) return `${n / 1_000}K`
  return n.toLocaleString("en-US")
}

// ---------------------------------------------------------------- inputs

export const ACCEPTS: ReadonlyArray<{ value: Modality; label: string }> = [
  { value: "image", label: "Vision" },
  { value: "pdf", label: "PDF" },
  { value: "audio", label: "Audio" },
  { value: "video", label: "Video" },
]
const ORDER: readonly Modality[] = ["text", "image", "pdf", "audio", "video", "file"]

/** Input types as the router wants them: always `text`, each once, nothing unknown. */
export const inputTypes = (list: readonly Modality[]): Modality[] => ORDER.filter((m) => m === "text" || list.includes(m))

export const acceptsWords = (list: readonly Modality[]) =>
  ACCEPTS.filter((a) => list.includes(a.value))
    .map((a) => a.label)
    .join(", ") || "Text"

// ---------------------------------------------------------------- the custom model form

/** What the person typed; a field left out was never touched. */
export interface Typed {
  name?: string
  context?: string
  accepts?: Modality[]
  efforts?: string
}

/** What is known of the form's model id without typing: this window's removed details, the API's list, models.dev. */
export interface Known {
  removed?: ModelDetails
  listed?: SourceModel
  directory?: DirectoryModel
}

type Origin = "typed" | "list" | "known" | null
interface Filled<T> {
  value: T
  from: Origin
}
export interface FormValues {
  name: Filled<string>
  context: Filled<string>
  accepts: Filled<Modality[]>
  efforts: Filled<string>
}

/** Vision starts on: the router sends images to an API's model unless it is told not to. */
const DEFAULT_ACCEPTS: Modality[] = ["image"]

/** Each field's value: what was typed, else what this window removed, else the API's list, else models.dev. */
export function formValues(typed: Typed, known: Known): FormValues {
  const { removed, listed, directory } = known
  const fill = <K extends "display_name" | "context_window" | "input_modalities" | "efforts", T>(
    mine: T | undefined,
    key: K,
    show: (v: NonNullable<ModelDetails[K]>) => T,
    blank: T
  ): Filled<T> => {
    if (mine !== undefined) return { value: mine, from: "typed" }
    const at: Array<[Origin, ModelDetails[K]]> = [
      ["known", removed?.[key]],
      ["list", listed?.[key] as ModelDetails[K]],
      ["known", directory?.[key] as ModelDetails[K]],
    ]
    for (const [from, v] of at) if (v != null && !(Array.isArray(v) && v.length === 0)) return { value: show(v as NonNullable<ModelDetails[K]>), from }
    return { value: blank, from: null }
  }
  return {
    name: fill(typed.name, "display_name", (v) => v, ""),
    context: fill(typed.context, "context_window", formatContext, ""),
    accepts: fill(typed.accepts, "input_modalities", (v) => [...v], DEFAULT_ACCEPTS),
    efforts: fill(typed.efforts, "efforts", (v) => v.join(", "), ""),
  }
}

/** An input type the form has no chip for stays as it is known. */
const withHidden = (accepts: readonly Modality[], known: readonly Modality[] | null | undefined) =>
  inputTypes(known?.includes("file") ? [...accepts, "file"] : accepts)

/**
 * The `details` of an add from the form, or undefined when it says no more than the API's own list does: the router
 * then takes them from the list itself, and automatic adding keeps routing the model.
 */
export function addDetails(id: string, values: FormValues, known: Known): ModelDetails | undefined {
  const { removed, listed, directory } = known
  const { name, context, accepts, efforts } = values
  const out: ModelDetails = {}
  let more = removed !== undefined
  const label = name.value.trim()
  if (label && label !== id) out.display_name = label
  const size = parseContext(context.value)
  if (size) out.context_window = size
  // Left alone and nothing known: unsaid, so the router keeps doing what it does.
  if (accepts.from !== null) out.input_modalities = withHidden(accepts.value, removed?.input_modalities ?? listed?.input_modalities ?? directory?.input_modalities)
  const levels = splitList(efforts.value)
  if (levels.length > 0) out.efforts = levels
  const fallback = removed?.default_effort ?? listed?.default_effort
  if (fallback && levels.includes(fallback)) out.default_effort = fallback
  if (out.display_name && name.from !== "list") more = true
  if (out.context_window && context.from !== "list") more = true
  if (out.input_modalities && accepts.from !== "list") more = true
  // Emptied efforts say something too, when the list has some.
  if (efforts.from !== "list" && (levels.length > 0 || (listed?.efforts?.length ?? 0) > 0)) more = true
  if (!more) return undefined
  const image = removed?.image_generation ?? listed?.image_generation ?? directory?.image_generation
  if (image !== undefined) out.image_generation = image
  return out
}

/** The `details` of a models.dev model added as it is. */
export function directoryDetails(m: DirectoryModel): ModelDetails {
  return {
    ...(m.display_name && m.display_name !== m.id ? { display_name: m.display_name } : {}),
    ...(m.context_window ? { context_window: m.context_window } : {}),
    ...(m.input_modalities?.length ? { input_modalities: inputTypes(m.input_modalities) } : {}),
    ...(m.efforts?.length ? { efforts: m.efforts } : {}),
    image_generation: m.image_generation,
  }
}

/**
 * An added model as its own route has it, for the edit form. The list lays the API's own values under whatever the
 * route leaves out, so a value cleared on the route would still show there.
 */
export function routedModel(m: SourceModel, r: ModelRoute): SourceModel {
  return {
    id: m.id,
    listed: m.listed,
    state: m.state,
    image_generation: r.image_generation,
    ...(r.display_name ? { display_name: r.display_name } : {}),
    ...(r.context_window ? { context_window: r.context_window } : {}),
    ...(r.input_modalities ? { input_modalities: r.input_modalities } : {}),
    ...(r.efforts?.length ? { efforts: r.efforts } : {}),
    ...(r.default_effort ? { default_effort: r.default_effort } : {}),
  }
}

const same = (a: readonly string[], b: readonly string[]) => a.length === b.length && a.every((x, i) => x === b[i])

/** The fields an edit changes, in the words of `PUT /api/models/{model}`: a field left as it was isn't here. */
export function editedFields(model: SourceModel, typed: Typed): Pick<ModelRouteSetBody, "display_name" | "context_window" | "input_modalities" | "efforts"> {
  const was = formValues({}, { listed: model })
  const out: ReturnType<typeof editedFields> = {}
  if (typed.name !== undefined && typed.name.trim() !== was.name.value) out.display_name = typed.name.trim() || null
  if (typed.context !== undefined) {
    const size = parseContext(typed.context)
    if (size !== undefined && size !== (model.context_window ?? null)) out.context_window = size
  }
  if (typed.accepts !== undefined) {
    const next = withHidden(typed.accepts, model.input_modalities)
    if (!same(next, inputTypes(was.accepts.value))) out.input_modalities = next
  }
  if (typed.efforts !== undefined) {
    const levels = splitList(typed.efforts)
    if (!same(levels, model.efforts ?? [])) out.efforts = levels.length > 0 ? levels : null
  }
  return out
}

/**
 * The whole `PUT` body of an edit. The router replaces tiers, aliases and the image flag with what it is sent, so they
 * go back as `route` has them now. A discovered route isn't saved yet: its efforts would be lost, so they go too.
 */
export function editBody(route: ModelRoute, fields: ReturnType<typeof editedFields>): ModelRouteSetBody {
  const body: ModelRouteSetBody = { tiers: route.tiers, aliases: route.aliases, image_generation: route.image_generation, ...fields }
  if (route.source && route.source.kind !== "explicit") {
    const efforts = fields.efforts === undefined ? (route.efforts ?? []) : (fields.efforts ?? [])
    if (efforts.length > 0) body.efforts = efforts
    if (route.default_effort && efforts.includes(route.default_effort)) body.default_effort = route.default_effort
  }
  return body
}
