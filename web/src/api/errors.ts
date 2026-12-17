export class ApiError extends Error {
  readonly status: number
  readonly kind: string
  constructor(status: number, kind: string, message: string) {
    super(message)
    this.status = status
    this.kind = kind
  }
}

/** What a request that never reached the router (`fetch` itself rejected) throws. */
export const networkError = () => new ApiError(0, "network", "Can't reach the router")
