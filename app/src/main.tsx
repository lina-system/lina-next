import { render } from "preact";
import { Boot } from "./boot";
import { bootstrapLabel } from "./data/http-source";
import { chooseSource } from "./data/select";
import { bindKeyboardInset } from "./keyboard-inset";
import { registerServiceWorker } from "./pwa";
import "./design/tokens.css";
import "./app.css";
import "./chat.css";
import "./views/view.css";

bindKeyboardInset();
registerServiceWorker();

const root = document.getElementById("app");
if (!root) throw new Error("missing #app");
render(<Boot source={chooseSource} label={bootstrapLabel()} />, root);
