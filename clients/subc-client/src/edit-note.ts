/** One change of a settings file and who made it, as `SubcProvider.configEditNote` sends it. */
export interface ConfigEditNote {
  /** The file's absolute path. */
  path: string;
  /** `sha256:` and the hex digest of the file's bytes before the change, or `null` where there was no file. */
  before: string | null;
  /** The same for the bytes after the change. */
  after: string | null;
  /** `tool` for a file tool, which is exact. `command` when the file changed while a command ran. */
  by: "tool" | "command";
  /** The agent's id. Leave it out when the session isn't one of a named agent. */
  agent_id?: string;
  /** Whether a worker of this agent made the change. */
  worker?: boolean;
  /** The command's own description, in the agent's words. */
  description?: string;
}
