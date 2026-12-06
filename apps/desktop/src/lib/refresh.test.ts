import { describe, expect, it, vi } from "vitest";
import { createHiddenRefreshGate, singleFlight } from "./refresh";

describe("single-flight refresh requests", () => {
  it("shares one in-flight request per key and starts a new one afterwards", async () => {
    let release: (value: string) => void = () => {};
    const run = vi.fn((range: string) => new Promise<string>((resolve) => { release = (value) => resolve(`${range}:${value}`); }));
    const load = singleFlight((range: string) => range, run);
    const first = load("today");
    const second = load("today");
    expect(second).toBe(first);
    expect(run).toHaveBeenCalledTimes(1);
    release("a");
    await expect(first).resolves.toBe("today:a");
    const third = load("today");
    expect(run).toHaveBeenCalledTimes(2);
    release("b");
    await expect(third).resolves.toBe("today:b");
  });

  it("keeps different keys independent and forgets failed requests", async () => {
    const run = vi.fn((range: string) => range === "bad" ? Promise.reject(new Error("nope")) : Promise.resolve(range));
    const load = singleFlight((range: string) => range, run);
    await expect(Promise.all([load("today"), load("month")])).resolves.toEqual(["today", "month"]);
    await expect(load("bad")).rejects.toThrow("nope");
    await expect(load("bad")).rejects.toThrow("nope");
    expect(run).toHaveBeenCalledTimes(4);
  });
});

describe("hidden dashboard refresh gate", () => {
  it("defers background changes while hidden and refreshes once when visible", () => {
    let hidden = false;
    const refresh = vi.fn();
    const gate = createHiddenRefreshGate(() => hidden);
    gate.notify(refresh);
    expect(refresh).toHaveBeenCalledTimes(1);
    hidden = true;
    for (let index = 0; index < 25; index += 1) gate.notify(refresh);
    gate.visibilityChanged(refresh);
    expect(refresh).toHaveBeenCalledTimes(1);
    expect(gate.stale).toBe(true);
    hidden = false;
    gate.visibilityChanged(refresh);
    gate.visibilityChanged(refresh);
    expect(refresh).toHaveBeenCalledTimes(2);
    expect(gate.stale).toBe(false);
  });
});
