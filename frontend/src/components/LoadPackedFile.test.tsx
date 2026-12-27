import { fireEvent, render, screen } from "@testing-library/react";
import { ToastContainer } from "react-toastify";
import { LoadPackedFile } from "./LoadPackedFile";

const pack = new File(["pack"], "pack.tar", { type: "application/x-tar" });

const upload = (fetchMock: jest.Mock) => {
  // Respond after a moment, like a real server: react-toastify drops an update
  // to a toast that it has not mounted yet.
  global.fetch = async (...args) => {
    await new Promise((resolve) => setTimeout(resolve, 50));
    return fetchMock(...args);
  };
  render(
    <>
      <LoadPackedFile />
      <ToastContainer />
    </>
  );
  // The file input has no role or usable label to find it by.
  // eslint-disable-next-line testing-library/no-node-access
  fireEvent.change(document.querySelector('input[type="file"]')!, {
    target: { files: [pack] },
  });
};

const rejectedWith = (status: number, json: () => Promise<any>) =>
  jest.fn().mockResolvedValue({ ok: false, status, json });

const errors = (...details: any[]) => async () => ({
  errors: details.map((detail) => ({ detail })),
});

// The toast's text once the upload has settled.
const settledToast = async (text: RegExp) => {
  const message = await screen.findByText(text);
  expect(screen.queryByText("uploaded successfully.")).not.toBeInTheDocument();
  return message;
};

test("shows the size limit hint of a pack over the limit", async () => {
  const detail =
    "pack file is too large to unpack; nothing was unpacked: its contents " +
    "unpack to more than the limit of 2147483648 bytes in total " +
    "(--max-unpacked-size)";
  upload(rejectedWith(400, errors(detail)));
  const message = await settledToast(/^upload failed: /);
  expect(message.textContent).toBe(`upload failed: ${detail}`);
});

test("shows the reason of any other rejection", async () => {
  upload(rejectedWith(400, errors("outer error", "its cause")));
  const message = await settledToast(/^upload failed: /);
  expect(message.textContent).toBe("upload failed: outer error: its cause");
  // Clicking the message, e.g. to select text, doesn't dismiss it.
  fireEvent.click(message);
  await new Promise((resolve) => setTimeout(resolve, 100));
  // A dismissed toast stays in the document while it animates out.
  // eslint-disable-next-line testing-library/no-node-access
  expect(message.closest(".Toastify__bounce-exit--top-right")).toBeNull();
});

test("shortens a long message but keeps the hint at its end", async () => {
  const hint = "over the limit of 1000 bytes per entry (--max-unpacked-entry-size)";
  upload(rejectedWith(400, errors(`too large: ${"a".repeat(5000)} ${hint}`)));
  const text = (await settledToast(/^upload failed: /)).textContent!;
  expect(text.length).toBeLessThanOrEqual("upload failed: ".length + 800);
  expect(text).toMatch(/^upload failed: too large: a+\.\.\.a+ /);
  expect(text.endsWith(hint)).toBe(true);
});

// Functions, because react-scripts resets mocks before each test.
test.each<[string, () => jest.Mock]>([
  [
    "a body that is not JSON",
    () =>
      rejectedWith(502, () =>
        Promise.reject(new SyntaxError("Unexpected token <"))
      ),
  ],
  ["a null body", () => rejectedWith(500, async () => null)],
  [
    "JSON of another shape",
    () => rejectedWith(500, async () => ({ errors: "no" })),
  ],
  [
    "unusable details",
    () => rejectedWith(500, errors(undefined, 42, " ")),
  ],
  [
    "a network error",
    () => jest.fn().mockRejectedValue(new TypeError("Failed to fetch")),
  ],
])("falls back to the generic message for %s", async (_name, fetchMock) => {
  upload(fetchMock());
  const message = await settledToast(/^upload failed/);
  expect(message.textContent).toBe("upload failed");
});

test("shows HTML in the message as inert text", async () => {
  const html = '<img src="x" onerror="alert(1)"><script>alert(2)</script>';
  upload(rejectedWith(400, errors(html)));
  const message = await settledToast(/^upload failed: /);
  expect(message.textContent).toBe(`upload failed: ${html}`);
  expect(message.innerHTML).toBe(
    "upload failed: " + html.replace(/</g, "&lt;").replace(/>/g, "&gt;")
  );
});

test("a successful upload is sent and reported as before", async () => {
  const fetchMock = jest.fn().mockResolvedValue({ ok: true, status: 200 });
  upload(fetchMock);
  expect(await screen.findByText("uploaded successfully.")).toBeInTheDocument();
  expect(screen.queryByText(/upload failed/)).not.toBeInTheDocument();
  expect(fetchMock).toHaveBeenCalledTimes(1);
  expect(fetchMock).toHaveBeenCalledWith("api/load-pack-file", {
    method: "put",
    body: pack,
  });
});
