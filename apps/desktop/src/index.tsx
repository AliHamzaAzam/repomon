/* @refresh reload */
import { render } from "solid-js/web";
import App from "./App";
import { installFileDropGuard } from "./fileDropGuard";
import "./index.css";
import { applyTheme, readTheme } from "./theme";

applyTheme(readTheme());
// Before anything renders: a file dropped outside the composer must never become the document.
installFileDropGuard();

render(() => <App />, document.getElementById("root") as HTMLElement);

