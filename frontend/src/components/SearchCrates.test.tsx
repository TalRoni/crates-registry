import { act, fireEvent, render, screen } from "@testing-library/react";
import { HashRouter } from "react-router-dom";
import App from "../App";

type Reply = { ok?: boolean; status?: number; json: () => Promise<any> };

const crate = (name: string, description: string | null = null) => ({
  name,
  max_version: "1.2.3",
  description,
});

const crates = (count: number) =>
  Array.from({ length: count }, (_, i) => crate(`lib-${i + 1}`));

const found = (list: any[], total = list.length): Reply => ({
  ok: true,
  status: 200,
  json: async () => ({ crates: list, meta: { total } }),
});

const failed = (status: number, json: () => Promise<any>): Reply => ({
  ok: false,
  status,
  json,
});

// Opens the app at a URL, as when following a shared link.
const open = (hash: string, reply?: Reply) => {
  window.location.hash = hash;
  const fetchMock = jest.fn();
  if (reply) {
    fetchMock.mockResolvedValue(reply);
  }
  global.fetch = fetchMock;
  render(
    <HashRouter>
      <App />
    </HashRouter>
  );
  return fetchMock;
};

const searchBox = () => screen.getByRole("searchbox", { name: "Crate name" });

const searchFor = (text: string) => {
  fireEvent.change(searchBox(), { target: { value: text } });
  fireEvent.click(screen.getByRole("button", { name: "Search" }));
};

const names = () =>
  screen.getAllByText(/^lib-\d+$/).map((element) => element.textContent);

const requests = (fetchMock: jest.Mock) =>
  fetchMock.mock.calls.map(([url]) => url);

test("finds crates and puts the query in the URL", async () => {
  const fetchMock = open(
    "#/search",
    found([crate("serde", "A serializer"), crate("serde_json")])
  );
  searchFor(" serde ");
  expect(await screen.findByText("serde")).toBeInTheDocument();
  expect(screen.getByText("serde_json")).toBeInTheDocument();
  expect(screen.getAllByText("1.2.3")).toHaveLength(2);
  expect(screen.getByText("A serializer")).toBeInTheDocument();
  expect(screen.getByRole("status")).toHaveTextContent("Showing 1-2 of 2");
  expect(screen.queryByRole("button", { name: "Next" })).toBeNull();
  expect(window.location.hash).toBe("#/search?q=serde");
  expect(requests(fetchMock)).toContain("api/v1/crates?q=serde&per_page=100");
});

test("is linked from the navigation bar", () => {
  open("#/manage-installations", found([]));
  fireEvent.click(screen.getByRole("link", { name: "Search crates" }));
  expect(searchBox()).toBeInTheDocument();
});

test("a shared URL runs its search", async () => {
  const fetchMock = open("#/search?q=a%26b%2Bc", found([crate("found")]));
  expect(await screen.findByText("found")).toBeInTheDocument();
  expect(searchBox()).toHaveValue("a&b+c");
  expect(requests(fetchMock)).toEqual([
    "api/v1/crates?q=a%26b%2Bc&per_page=100",
  ]);
});

test("says so if nothing matches", async () => {
  open("#/search?q=nope", found([]));
  expect(await screen.findByText('No crates match "nope".')).toBeInTheDocument();
  expect(screen.queryByText(/^Showing/)).toBeNull();
});

test.each(["#/search", "#/search?q=", "#/search?q=%20"])(
  "asks for a name instead of searching for an empty query (%s)",
  (hash) => {
    const fetchMock = open(hash);
    expect(screen.getByText(/^Enter all or part/)).toBeInTheDocument();
    searchFor("  ");
    expect(screen.getByText(/^Enter all or part/)).toBeInTheDocument();
    expect(fetchMock).not.toHaveBeenCalled();
  }
);

test("clearing the query clears the results", async () => {
  open("#/search?q=lib", found(crates(1)));
  await screen.findByText("lib-1");
  searchFor("");
  expect(await screen.findByText(/^Enter all or part/)).toBeInTheDocument();
  expect(screen.queryByText("lib-1")).toBeNull();
  expect(window.location.hash).toBe("#/search");
});

test("pages through the results without searching again", async () => {
  const fetchMock = open("#/search?q=lib", found(crates(45)));
  expect(await screen.findByText("Showing 1-20 of 45")).toBeInTheDocument();
  expect(names()).toEqual(crates(20).map(({ name }) => name));
  expect(screen.getByRole("button", { name: "Previous" })).toBeDisabled();
  expect(screen.queryByText(/^Only the first/)).toBeNull();

  fireEvent.click(screen.getByRole("button", { name: "Next" }));
  expect(await screen.findByText("Showing 21-40 of 45")).toBeInTheDocument();
  expect(window.location.hash).toBe("#/search?q=lib&page=2");
  fireEvent.click(screen.getByRole("button", { name: "Next" }));
  expect(await screen.findByText("Showing 41-45 of 45")).toBeInTheDocument();
  expect(names()).toEqual(["lib-41", "lib-42", "lib-43", "lib-44", "lib-45"]);
  expect(screen.getByRole("button", { name: "Next" })).toBeDisabled();

  fireEvent.click(screen.getByRole("button", { name: "Previous" }));
  expect(await screen.findByText("Showing 21-40 of 45")).toBeInTheDocument();
  expect(fetchMock).toHaveBeenCalledTimes(1);
});

test("a new search starts at the first page", async () => {
  open("#/search?q=lib&page=2", found(crates(45)));
  expect(await screen.findByText("Showing 21-40 of 45")).toBeInTheDocument();
  searchFor("lib-");
  expect(await screen.findByText("Showing 1-20 of 45")).toBeInTheDocument();
  expect(window.location.hash).toBe("#/search?q=lib-");
});

test("going back and the navigation link update the box and results", async () => {
  const fetchMock = open("#/search?q=lib-1", found([crate("lib-1")]));
  await screen.findByText("lib-1");
  fetchMock.mockResolvedValue(found([crate("lib-2")]));
  searchFor("lib-2");
  await screen.findByText("lib-2");
  // Searching again must not need a second step back.
  fireEvent.click(screen.getByRole("button", { name: "Search" }));
  await screen.findByText("lib-2");

  fetchMock.mockResolvedValue(found([crate("lib-1")]));
  act(() => window.history.back());
  expect(await screen.findByText("lib-1")).toBeInTheDocument();
  expect(searchBox()).toHaveValue("lib-1");

  fireEvent.click(screen.getByRole("link", { name: "Search crates" }));
  expect(await screen.findByText(/^Enter all or part/)).toBeInTheDocument();
  expect(searchBox()).toHaveValue("");
  expect(screen.queryByText("lib-1")).toBeNull();
});

test("tells that matches beyond the server's limit are not shown", async () => {
  open("#/search?q=lib&page=5", found(crates(100), 250));
  expect(await screen.findByText("Showing 81-100 of 250")).toBeInTheDocument();
  expect(screen.getByText(/^Only the first 100 matches/)).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Next" })).toBeDisabled();
});

test.each([
  ["0", "1-20"],
  ["-3", "1-20"],
  ["x", "1-20"],
  ["1.5", "1-20"],
  ["99", "41-45"],
  ["Infinity", "41-45"],
])("page=%s in the URL shows %s", async (page, range) => {
  open(`#/search?q=lib&page=${page}`, found(crates(45)));
  expect(await screen.findByText(`Showing ${range} of 45`)).toBeInTheDocument();
});

test("shows HTML in the query and in crates as inert text", async () => {
  const html = '<img src="x" onerror="alert(1)"><script>alert(2)</script>';
  const hash = `#/search?q=${encodeURIComponent(html)}`;
  const fetchMock = open(hash, found([crate("evil", html)]));
  const description = await screen.findByText(html);
  expect(description.innerHTML).toBe(
    html.replace(/</g, "&lt;").replace(/>/g, "&gt;")
  );
  expect(searchBox()).toHaveValue(html);

  fetchMock.mockResolvedValue(found([]));
  searchFor(`${html}!`);
  const message = await screen.findByText(/^No crates match/);
  expect(message.textContent).toBe(`No crates match "${html}!".`);
  expect(message.innerHTML).not.toContain("<");
  expect(screen.queryByRole("img")).toBeNull();
});

test("shows the server's reason, and can search again", async () => {
  const detail = "search query is too long: at most 256 bytes are allowed";
  const fetchMock = open(
    "#/search?q=lib",
    failed(400, async () => ({ errors: [{ detail }] }))
  );
  expect(await screen.findByRole("alert")).toHaveTextContent(
    `The search failed: ${detail}`
  );
  fetchMock.mockResolvedValue(found(crates(1)));
  fireEvent.click(screen.getByRole("button", { name: "Search" }));
  expect(await screen.findByText("lib-1")).toBeInTheDocument();
  expect(screen.queryByRole("alert")).toBeNull();
});

const notJson = () => Promise.reject(new SyntaxError("Unexpected token <"));

test.each<[string, () => Promise<any>]>([
  ["an error that is not JSON", async () => failed(502, notJson)],
  ["an error of another shape", async () => failed(500, async () => null)],
  ["a success that is not JSON", async () => ({ ok: true, json: notJson })],
  ["a success of another shape", async () => ({ ok: true, json: async () => ({}) })],
  ["a network error", () => Promise.reject(new TypeError("Failed to fetch"))],
])("shows a generic message for %s", async (_name, reply) => {
  const fetchMock = open("#/search");
  fetchMock.mockImplementation(reply);
  searchFor("lib");
  expect((await screen.findByRole("alert")).textContent).toBe(
    "The search failed"
  );
});

test("a slow response doesn't replace a newer search", async () => {
  const replies: { [url: string]: (reply: Reply) => void } = {};
  const fetchMock = open("#/search");
  fetchMock.mockImplementation(
    (url: string) => new Promise((resolve) => (replies[url] = resolve))
  );
  searchFor("old");
  expect(await screen.findByText("Searching...")).toBeInTheDocument();
  searchFor("new");
  await act(async () =>
    replies["api/v1/crates?q=new&per_page=100"](found([crate("new-lib")]))
  );
  expect(await screen.findByText("new-lib")).toBeInTheDocument();
  await act(async () =>
    replies["api/v1/crates?q=old&per_page=100"](found([crate("old-lib")]))
  );
  expect(screen.getByText("new-lib")).toBeInTheDocument();
  expect(screen.queryByText("old-lib")).toBeNull();
});
