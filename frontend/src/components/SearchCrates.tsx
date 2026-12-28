import { FC, FormEvent, useEffect, useState } from "react";
import { Alert, Button, Form, ListGroup } from "react-bootstrap";
import { useSearchParams } from "react-router-dom";

// The search endpoint returns at most this many crates and has no offset, so
// paging happens here, within the first matches.
const MAX_RESULTS = 100;
const PAGE_SIZE = 20;
const SEARCH_FAILED = "The search failed";

type Crate = {
  name: string;
  max_version: string;
  description: string | null;
};

type SearchState =
  | { status: "loading" }
  | { status: "error"; message: string }
  | { status: "done"; crates: Crate[]; total: number };

const searchCrates = async (
  query: string,
  signal: AbortSignal
): Promise<SearchState> => {
  const response = await fetch(
    `api/v1/crates?q=${encodeURIComponent(query)}&per_page=${MAX_RESULTS}`,
    { signal }
  );
  // Anything that is not the server's JSON (e.g. a proxy's HTML page) gives
  // the generic message.
  const body = await response.json().catch(() => null);
  if (!response.ok) {
    const detail = body?.errors?.[0]?.detail;
    return {
      status: "error",
      message:
        typeof detail === "string"
          ? `${SEARCH_FAILED}: ${detail}`
          : SEARCH_FAILED,
    };
  }
  if (!Array.isArray(body?.crates) || typeof body?.meta?.total !== "number") {
    return { status: "error", message: SEARCH_FAILED };
  }
  return { status: "done", crates: body.crates, total: body.meta.total };
};

export const SearchCrates: FC = () => {
  // The URL holds the query and page, so that a search can be shared and the
  // browser's back button works.
  const [params, setParams] = useSearchParams();
  const query = (params.get("q") ?? "").trim();
  const [input, setInput] = useState(query);
  const [attempt, setAttempt] = useState(0);
  const [search, setSearch] = useState<SearchState>({ status: "loading" });

  useEffect(() => setInput(query), [query]);

  useEffect(() => {
    if (!query) {
      return;
    }
    // Aborted when the query changes, so a slow response can't replace the
    // results of a newer search.
    const controller = new AbortController();
    setSearch({ status: "loading" });
    searchCrates(query, controller.signal)
      .catch((): SearchState => ({ status: "error", message: SEARCH_FAILED }))
      .then((result) => {
        if (!controller.signal.aborted) {
          setSearch(result);
        }
      });
    return () => controller.abort();
  }, [query, attempt]);

  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    const q = input.trim();
    // Searching for the same text again retries it, without a second entry in
    // the browser history.
    setParams(q ? { q } : {}, { replace: q === query });
    setAttempt((count) => count + 1);
  };

  return (
    <div className="px-5">
      <h3 className="my-4 text-center">Search Crates</h3>
      <Form className="d-flex mb-3" role="search" onSubmit={onSubmit}>
        <Form.Control
          type="search"
          aria-label="Crate name"
          placeholder="Crate name"
          value={input}
          onChange={(event) => setInput(event.target.value)}
        />
        <Button type="submit" className="ms-2">
          Search
        </Button>
      </Form>
      {!query && <p>Enter all or part of a crate name to search for it.</p>}
      {query && search.status === "loading" && <p role="status">Searching...</p>}
      {query && search.status === "error" && (
        <Alert variant="danger" className="text-break">
          {search.message}
        </Alert>
      )}
      {query && search.status === "done" && (
        <SearchResults
          query={query}
          crates={search.crates}
          total={search.total}
          page={Number(params.get("page"))}
          onPage={(page) => setParams({ q: query, page: String(page) })}
        />
      )}
    </div>
  );
};

type SearchResultsProps = {
  query: string;
  crates: Crate[];
  total: number;
  page: number;
  onPage: (page: number) => void;
};

const SearchResults: FC<SearchResultsProps> = ({
  query,
  crates,
  total,
  page: requestedPage,
  onPage,
}) => {
  if (total === 0) {
    return (
      <p role="status" className="text-break">
        No crates match "{query}".
      </p>
    );
  }
  const pages = Math.max(1, Math.ceil(crates.length / PAGE_SIZE));
  // The page comes from the URL, so it can be anything.
  const page = Math.min(Math.max(1, Math.floor(requestedPage) || 1), pages);
  const start = (page - 1) * PAGE_SIZE;
  const shown = crates.slice(start, start + PAGE_SIZE);
  return (
    <>
      <p role="status">
        Showing {shown.length ? `${start + 1}-${start + shown.length}` : 0} of{" "}
        {total}
      </p>
      {total > MAX_RESULTS && (
        <p>
          Only the first {MAX_RESULTS} matches can be shown. Use a longer name
          to narrow the search.
        </p>
      )}
      <ListGroup className="mb-3">
        {/* Rendered as text, so markup in a crate's fields stays inert. */}
        {shown.map(({ name, max_version, description }) => (
          <ListGroup.Item key={name} className="text-break">
            <strong>{name}</strong>{" "}
            <span className="text-muted">{max_version}</span>
            {description && <div>{description}</div>}
          </ListGroup.Item>
        ))}
      </ListGroup>
      {pages > 1 && (
        <nav aria-label="Result pages" className="mb-3">
          <Button
            variant="outline-secondary"
            disabled={page === 1}
            onClick={() => onPage(page - 1)}
          >
            Previous
          </Button>
          <span className="mx-3">
            Page {page} of {pages}
          </span>
          <Button
            variant="outline-secondary"
            disabled={page === pages}
            onClick={() => onPage(page + 1)}
          >
            Next
          </Button>
        </nav>
      )}
    </>
  );
};
