import { HashtagIcon } from "@hugeicons/core-free-icons";
import { lazy, Suspense, type ReactNode } from "react";
import type { AttachmentRecord } from "../lib/attachments";
import type { AttachmentCapabilityStatus } from "../lib/modelCapabilities";
import type { Snippet } from "../lib/snippets";
import { Chip } from "./Chip";

// Text/command chips stay available at startup. The attachment-specific
// popovers, preview and archive browser load only when actual files are added.
const FileAttachmentChips = lazy(() =>
  import("./FileAttachmentChips").then((m) => ({
    default: m.FileAttachmentChips,
  })),
);

type CommandChip = { name: string; label: string; icon: typeof HashtagIcon };

type Props = {
  files: AttachmentRecord[];
  onRemoveFile: (id: string) => void;
  onMaterializeArchiveEntry: (
    archiveAttachmentId: string,
    entryIndex: number,
  ) => Promise<void>;
  snippets: Snippet[];
  onRemoveSnippet: (id: string) => void;
  commands: CommandChip[];
  onRemoveCommand: (name: string) => void;
  attachmentCapabilities?: Readonly<Record<string, AttachmentCapabilityStatus>>;
  modelLabel?: string;
  /** Passive chips rendered before the attachment chips (e.g. cwd + branch). */
  leading?: ReactNode;
};

export function ChipsRow({
  files,
  onRemoveFile,
  onMaterializeArchiveEntry,
  snippets,
  onRemoveSnippet,
  commands,
  onRemoveCommand,
  attachmentCapabilities,
  modelLabel,
  leading,
}: Props) {
  const hasAttachments =
    files.length > 0 || snippets.length > 0 || commands.length > 0;
  if (!leading && !hasAttachments) return null;
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {leading}
      {commands.map((cmd) => (
        <Chip
          key={`cmd-${cmd.name}`}
          icon={cmd.icon}
          title={cmd.label}
          onRemove={() => onRemoveCommand(cmd.name)}
          removeLabel="Remove command"
        >
          #{cmd.name}
        </Chip>
      ))}
      {snippets.map((s) => (
        <Chip
          key={`snip-${s.id}`}
          tone="primary"
          icon={HashtagIcon}
          title={s.description || s.name}
          onRemove={() => onRemoveSnippet(s.id)}
          removeLabel="Remove snippet"
        >
          {s.handle}
        </Chip>
      ))}
      {files.length > 0 && (
        <Suspense
          fallback={files.map((file) => (
            <Chip key={file.id} title={file.displayName} tone="neutral">
              {file.displayName}
            </Chip>
          ))}
        >
          <FileAttachmentChips
            files={files}
            onRemoveFile={onRemoveFile}
            onMaterializeArchiveEntry={onMaterializeArchiveEntry}
            attachmentCapabilities={attachmentCapabilities}
            modelLabel={modelLabel}
          />
        </Suspense>
      )}
    </div>
  );
}
