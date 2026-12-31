export class ApiError extends Error {
  readonly status: number
  readonly kind: string
  /** The router's whole `error` object, for the errors that say more than their message (a model's `state`). */
  readonly info: Readonly<Record<string, unknown>>
  constructor(status: number, kind: string, message: string, info: Readonly<Record<string, unknown>> = {}) {
    super(message)
    this.status = status
    this.kind = kind
    this.info = info
  }
}

/** What a request that never reached the router (`fetch` itself rejected) throws. */
export const networkError = () => new ApiError(0, "network", "Can't reach the router")
