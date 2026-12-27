import { FC } from "react";
import { Button } from "react-bootstrap";
import { FileUploader } from "react-drag-drop-files";
import Highlight from "react-highlight";
import { toast } from "react-toastify";

const UPLOAD_FAILED = "upload failed";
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

const uploadPack = async (file: any): Promise<void> => {
  const response = await fetch("api/load-pack-file", {
    method: "put",
    body: file,
  }).catch(() => null);
  // fetch() also resolves for error statuses, so check for them here.
  if (!response?.ok) {
    throw new Error(
      response ? await rejectionMessage(response) : UPLOAD_FAILED
    );
  }
};

export const LoadPackedFile: FC = () => {
  const handleChange = (file: any) => {
    toast.promise<void, Error>(uploadPack(file), {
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
      <FileUploader handleChange={handleChange} name="file" types={["tar"]}>
        <div className="ml-3 px-4 py-2 border border-info rounded d-flex flex-column justify-content-center">
          <Button className="d-block">Select file...</Button>
          <span>or drag and drop file here</span>
        </div>
      </FileUploader>
    </div>
  );
};
