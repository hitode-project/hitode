const KEY = "adv-launcher.intro-choice";

function load(): Record<string, string> {
  try {
    const raw = localStorage.getItem(KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    const clean: Record<string, string> = {};
    for (const [id, value] of Object.entries(parsed)) {
      if (typeof value === "string" && value.length > 0 && value.length <= 40) clean[id] = value;
    }
    return clean;
  } catch {
    return {};
  }
}

const choices = $state<Record<string, string>>(load());

function persist(): void {
  try {
    if (Object.keys(choices).length) localStorage.setItem(KEY, JSON.stringify(choices));
    else localStorage.removeItem(KEY);
  } catch {
    // Storage may be unavailable.
  }
}

export function introChoice(gameId: string): string | undefined {
  return choices[gameId];
}

export function setIntroChoice(gameId: string, key: string | undefined): void {
  if (!key) delete choices[gameId];
  else choices[gameId] = key;
  persist();
}
