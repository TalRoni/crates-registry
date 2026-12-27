import { FC, useState } from "react";
import { Button, Form } from "react-bootstrap";
import { FileUploader } from "react-drag-drop-files";
import Highlight from "react-highlight";
import { toast } from "react-toastify";

const UPLOAD_FAILED = "upload failed";
const NO_TOKEN = `${UPLOAD_FAILED}: enter the registry token first`;
const BAD_TOKEN = `${UPLOAD_FAILED}: missing or wrong token`;
const MAX_MESSAGE_LENGTH = 800;

// Cuts from the middle: a size limit message can start with a long path from
// the pack, and names the option to raise (e.g. --max-unpacked-size) at the end.
const shorten = (message: string): string => {
  if (message.length <= MAX_MESSAGE_LENGTH) {
    return message;
  }
  const half = Math.floor((MAX_MESSAGE_LENGTH - 3) / 2);
  return `${message.slice(0, half)}...${message.slice(-half)}`;
};

// The server reports errors as {"errors": [{"detail": "..."}]}, outermost
// first. Anything else (e.g. a proxy's HTML page) gives the generic message.
const rejectionMessage = async (response: Response): Promise<string> => {
  const body = await response.json().catch(() => null);
  const errors: any[] = Array.isArray(body?.errors) ? body.errors : [];
  const detail = errors
    .map((error) => error?.detail)
    .filter((detail) => typeof detail === "string" && detail.trim() !== "")
    .join(": ");
  return detail ? `${UPLOAD_FAILED}: ${shorten(detail)}` : UPLOAD_FAILED;
};

const uploadPack = async (file: any, tokenInput: string): Promise<void> => {
  // Also accept the `Bearer <token>` form that `cargo login` needs.
  const token = tokenInput.trim().replace(/^Bearer(\s+|$)/i, "");
  if (!token) {
    throw new Error(NO_TOKEN);
  }
  const response = await fetch("api/load-pack-file", {
    method: "put",
    headers: { Authorization: `Bearer ${token}` },
    body: file,
  }).catch(() => null);
  if (response?.status === 403) {
    throw new Error(BAD_TOKEN);
  }
  // fetch() also resolves for error statuses, so check for them here.
  if (!response?.ok) {
    throw new Error(
      response ? await rejectionMessage(response) : UPLOAD_FAILED
    );
  }
};

export const LoadPackedFile: FC = () => {
  // Only kept in memory: don't store the token or put it in a URL.
  const [token, setToken] = useState("");
  const [uploads, setUploads] = useState(0);

  const handleChange = (file: any) => {
    // Remounts the file input: browsers don't report picking the same file
    // again, which is what one does after correcting the token.
    setUploads((count) => count + 1);
    toast.promise<void, Error>(uploadPack(file, token), {
      error: {
        // Rendered as text, so markup in the message stays inert.
        render: ({ data }) => (
          <span className="text-break">{data?.message ?? UPLOAD_FAILED}</span>
        ),
        // Keep it open until the close button is used, so that the message can
        // be read and an option name copied from it.
        autoClose: false,
        closeOnClick: false,
        draggable: false,
      },
      pending: "uploading",
      success: "uploaded successfully.",
    });
  };

  return (
    <div className="ms-5">
      <div>You can import a new Rust toolchain using the pack command:</div>
      <Highlight className="text-start shell-session">
        crates-registry pack --pack_file /path/to/dst.tar --platforms
        x86_64-unknown-linux-gnu --rust-versions nightly-20-12-2022
      </Highlight>
      <div className="pb-3">
        Run crates-registry pack --help for more information
      </div>
      <Form.Group className="pb-3" controlId="registry-token">
        <Form.Label>Registry token</Form.Label>
        <Form.Control
          type="password"
          autoComplete="off"
          className="w-auto"
          value={token}
          onChange={(event) => setToken(event.target.value)}
        />
        <Form.Text>
          The server's shared token. It is not saved, so enter it again after
          leaving this page.
        </Form.Text>
      </Form.Group>
      <FileUploader
        key={uploads}
        handleChange={handleChange}
        name="file"
        types={["tar"]}
      >
        <div className="ml-3 px-4 py-2 border border-info rounded d-flex flex-column justify-content-center">
          <Button className="d-block">Select file...</Button>
          <span>or drag and drop file here</span>
        </div>
      </FileUploader>
    </div>
  );
};
