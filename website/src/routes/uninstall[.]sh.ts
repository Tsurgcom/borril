import { createFileRoute } from "@tanstack/react-router";
import { gitConfig } from "@/lib/shared";

export const Route = createFileRoute("/uninstall.sh")({
  server: {
    handlers: {
      GET: () =>
        Response.redirect(
          `https://raw.githubusercontent.com/${gitConfig.user}/${gitConfig.repo}/${gitConfig.releaseBranch}/scripts/uninstall.sh`,
          302,
        ),
    },
  },
});
