import { getVersion } from "@tauri-apps/api/app";
import clsx from "clsx";
import { ArrowUpRight, Download, MessageSquare, RefreshCw } from "lucide-react";
import { useEffect, useState } from "react";
import { api } from "../../lib/api";
import { formatRelative } from "../../lib/format";
import { useUi } from "../../stores/ui";
import { useUpdates } from "../../stores/updates";
import { Mark } from "../Mark";
import { Switch } from "../Switch";
import { Section, Card, Row, Button, IconBox } from "./parts";

export function About() {
  const setOnboarding = useUi((s) => s.setOnboarding);
  const toast = useUi((s) => s.toast);
  const [version, setVersion] = useState("");
  useEffect(() => {
    getVersion().then(setVersion, () => {});
  }, []);

  const visit = (page: Parameters<typeof api.openWebsite>[0]) =>
    api.openWebsite(page).catch((e) => toast(String(e), "error"));

  return (
    <Section title="About">
      <Card>
        <Row
          icon={
            <IconBox>
              <Mark className="size-[18px]" />
            </IconBox>
          }
          title={`Paperlight ${version}`}
          hint="Every document on this PC, one search away. Free and open source (MIT)."
        >
          <Button onClick={() => setOnboarding(true)}>Show welcome screens</Button>
        </Row>
        <Row
          icon={
            <IconBox>
              <GitHubMark className="size-4" />
            </IconBox>
          }
          title="Made by webKing021"
          hint="See my other projects on GitHub, or get in touch."
        >
          <Button onClick={() => visit("author")}>
            GitHub profile
            <ArrowUpRight className="size-3.5" strokeWidth={2} />
          </Button>
        </Row>
        <Updates />
        <Row
          icon={
            <IconBox>
              <MessageSquare className="size-4" strokeWidth={1.7} />
            </IconBox>
          }
          title="Release notes and feedback"
          hint="See what changed, report a problem or suggest an idea."
        >
          <Button onClick={() => visit("releases")}>Release notes</Button>
          <Button onClick={() => visit("issues")}>Report an issue</Button>
          <Button onClick={() => visit("repo")}>
            Source code
            <ArrowUpRight className="size-3.5" strokeWidth={2} />
          </Button>
        </Row>
      </Card>
    </Section>
  );
}

/**
 * Paperlight looks for new versions on GitHub releases and installs them itself. Only a Linux
 * copy built from source can't, and is led to the downloads instead (see stores/updates.ts).
 */
function Updates() {
  const status = useUpdates((s) => s.status);
  const checkedAt = useUpdates((s) => s.checkedAt);
  const auto = useUpdates((s) => s.auto);
  const setAuto = useUpdates((s) => s.setAuto);
  const checkNow = useUpdates((s) => s.checkNow);
  const install = useUpdates((s) => s.install);
  const openDialog = useUpdates((s) => s.openDialog);
  const inApp = useUpdates((s) => s.inApp);

  let hint: string;
  switch (status.state) {
    case "checking":
      hint = "Checking for updates…";
      break;
    case "current":
      hint = `You're up to date · checked ${formatRelative(checkedAt)}`;
      break;
    case "available":
      hint = inApp
        ? `Paperlight ${status.version} is ready to install. Your index, favourites and tags are kept.`
        : `Paperlight ${status.version} is out. Download the new package and install it over this one; your index, favourites and tags are kept.`;
      break;
    case "downloading":
      hint = status.total
        ? `Downloading ${status.version}… ${Math.round((status.received / status.total) * 100)}%`
        : `Downloading ${status.version}…`;
      break;
    case "installing":
      hint = `Installing ${status.version}. Paperlight will close and reopen by itself.`;
      break;
    case "error":
      hint = status.message;
      break;
    default:
      hint = checkedAt
        ? `Last checked ${formatRelative(checkedAt)}`
        : "New versions install from inside the app.";
  }
  const busy = status.state === "checking" || status.state === "downloading" || status.state === "installing";

  return (
    <>
      <Row
        icon={
          <IconBox>
            <Download className="size-4" strokeWidth={1.7} />
          </IconBox>
        }
        title="Updates"
        hint={<span className={clsx(status.state === "error" && "text-danger")}>{hint}</span>}
      >
        {status.state === "available" ? (
          <Button
            tone="primary"
            onClick={() => {
              // Otherwise install() only opens the releases page.
              if (inApp) openDialog();
              install();
            }}
          >
            {inApp ? (
              "Update now"
            ) : (
              <>
                Get the update
                <ArrowUpRight className="size-3.5" strokeWidth={2} />
              </>
            )}
          </Button>
        ) : (
          <Button onClick={() => checkNow(true)} disabled={busy}>
            <RefreshCw className={clsx("size-3.5", status.state === "checking" && "animate-spin")} strokeWidth={2} />
            Check for updates
          </Button>
        )}
      </Row>
      <Row
        title="Check for updates automatically"
        hint="Paperlight works fully offline; this only looks for new versions. Nothing downloads until you choose Update now."
        className="pl-[62px]"
      >
        <Switch checked={auto} onChange={setAuto} label="Check for updates automatically" />
      </Row>
    </>
  );
}

/** GitHub's mark (Octicons, MIT), drawn in the current text colour. */
function GitHubMark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 16 16" className={className} aria-hidden="true" fill="currentColor">
      <path d="M8 0c4.42 0 8 3.58 8 8a8.013 8.013 0 0 1-5.45 7.59c-.4.08-.55-.17-.55-.38 0-.27.01-1.13.01-2.2 0-.75-.25-1.23-.54-1.48 1.78-.2 3.65-.88 3.65-3.95 0-.88-.31-1.59-.82-2.15.08-.2.36-1.02-.08-2.12 0 0-.67-.22-2.2.82-.64-.18-1.32-.27-2-.27-.68 0-1.36.09-2 .27-1.53-1.03-2.2-.82-2.2-.82-.44 1.1-.16 1.92-.08 2.12-.51.56-.82 1.28-.82 2.15 0 3.06 1.86 3.75 3.64 3.95-.23.2-.44.55-.51 1.07-.46.21-1.61.55-2.33-.66-.15-.24-.6-.83-1.23-.82-.67.01-.27.38.01.53.34.19.73.9.82 1.13.16.45.68 1.31 2.69.94 0 .67.01 1.3.01 1.49 0 .21-.15.45-.55.38A7.995 7.995 0 0 1 0 8c0-4.42 3.58-8 8-8Z" />
    </svg>
  );
}
