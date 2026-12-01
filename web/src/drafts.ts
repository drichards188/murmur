// Half-typed decision notes, kept across a drawer switch (the dock unmounts the old drawer, so a
// card's own state is lost). Keyed by intent id, cleared when the decision goes through. Memory
// only: a reload drops them, and nothing here is logged or sent.
const notes = new Map<number, string>()

export function getDraft(id: number): string {
  return notes.get(id) ?? ''
}

export function setDraft(id: number, text: string): void {
  if (text) notes.set(id, text)
  else notes.delete(id)
}

export function clearDraft(id: number): void {
  notes.delete(id)
}

export function draftCount(): number {
  return notes.size
}
