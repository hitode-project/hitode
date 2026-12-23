import { mount } from "svelte";
import "./themes.css";
import "./app.css";
import "./subpages.css";
import "./controls.css";
import "./covers.css";
import App from "./App.svelte";
import { preview } from "./lib/bridge";
import { library } from "./lib/library.svelte";
import { nav } from "./lib/nav.svelte";

if (import.meta.env.DEV && preview && !location.hash && new URLSearchParams(location.search).has("game")) {
  nav.go({ name: "game", gameId: library.games[0]!.id });
}

// WebKit only applies :active (the press feedback) on touch once a touch listener exists.
document.addEventListener("touchstart", () => {}, { passive: true });

const target = document.getElementById("app");
if (!target) throw new Error("missing #app");

export default mount(App, { target });
