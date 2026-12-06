/**
 * Shares one in-flight promise between identical concurrent requests, so bursts of
 * refresh triggers (events, focus, explicit actions) cost one native call.
 */
export function singleFlight<A extends unknown[], T>(
  key: (...args: A) => string,
  run: (...args: A) => Promise<T>,
): (...args: A) => Promise<T> {
  const inFlight = new Map<string, Promise<T>>();
  return (...args: A) => {
    const id = key(...args);
    const pending = inFlight.get(id);
    if (pending) return pending;
    const request = run(...args).finally(() => {
      if (inFlight.get(id) === request) inFlight.delete(id);
    });
    inFlight.set(id, request);
    return request;
  };
}

/**
 * Defers background "data changed" notifications while the page is hidden and turns
 * any number of them into a single refresh when it becomes visible again.
 */
export function createHiddenRefreshGate(isHidden: () => boolean) {
  let stale = false;
  return {
    /** A background change arrived. */
    notify(refresh: () => void) {
      if (isHidden()) stale = true;
      else refresh();
    },
    /** Call from a `visibilitychange` listener. */
    visibilityChanged(refresh: () => void) {
      if (!isHidden() && stale) {
        stale = false;
        refresh();
      }
    },
    get stale() {
      return stale;
    },
  };
}
