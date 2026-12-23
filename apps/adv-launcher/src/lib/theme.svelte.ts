import { MediaQuery } from "svelte/reactivity";
import { prefs } from "./prefs.svelte";

const system = new MediaQuery("(prefers-color-scheme: dark)");

/** The theme on screen, after the system's choice has been resolved. */
export const theme = {
  get dark() { return prefs.theme === "dark" || (prefs.theme === "system" && system.current); },
};
