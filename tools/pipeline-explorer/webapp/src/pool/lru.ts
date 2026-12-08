/**
 * A map that holds at most `capacity` entries, dropping the least recently
 * used one to make room. Reading an entry with `get` counts as a use.
 */
export class Lru<K, V> {
    private readonly entries = new Map<K, V>();
    readonly capacity: number;

    constructor(capacity: number) {
        if (!(capacity >= 1)) throw new Error(`LRU capacity must be at least 1, not ${capacity}`);
        this.capacity = capacity;
    }

    get size(): number {
        return this.entries.size;
    }

    get(key: K): V | undefined {
        const value = this.entries.get(key);
        if (value === undefined) return undefined;
        // A Map iterates in insertion order, so re-inserting moves the entry
        // to the most recent end.
        this.entries.delete(key);
        this.entries.set(key, value);
        return value;
    }

    /** The value, without counting as a use. */
    peek(key: K): V | undefined {
        return this.entries.get(key);
    }

    has(key: K): boolean {
        return this.entries.has(key);
    }

    set(key: K, value: V) {
        this.entries.delete(key);
        this.entries.set(key, value);
        while (this.entries.size > this.capacity) {
            const oldest = this.entries.keys().next().value as K;
            this.entries.delete(oldest);
        }
    }

    delete(key: K): boolean {
        return this.entries.delete(key);
    }

    /** Every key, least recently used first. */
    keys(): K[] {
        return [...this.entries.keys()];
    }

    /** Drops every entry `keep` says no to. */
    retain(keep: (key: K) => boolean) {
        for (const key of [...this.entries.keys()]) {
            if (!keep(key)) this.entries.delete(key);
        }
    }
}
