// The app itself on a page of its own, for test/notification-sound.test.ts; the server is played by the test.
import { createRoot } from "react-dom/client";
import { App } from "@/components/App";
import { TooltipProvider } from "@/components/ui/tooltip";

createRoot(document.getElementById("root")!).render(
  <TooltipProvider>
    <App user={{ name: "Test User", email: "test.user@contoso.example", role: "user" }} desktopUrl="/desktop/{n}/" />
  </TooltipProvider>,
);
