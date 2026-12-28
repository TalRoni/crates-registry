import { fireEvent, render, screen } from "@testing-library/react";
import { parse } from "smol-toml";
import { Home } from "./Home";

const realLocation = window.location;

const setLocation = (location: any) => {
  // jsdom's location can't be changed to another origin, only replaced.
  delete (window as any).location;
  (window as any).location = location;
};

afterEach(() => setLocation(realLocation));

const renderAt = async (url: string) => {
  setLocation(new URL(url));
  global.fetch = jest.fn().mockResolvedValue({
    ok: true,
    json: async () => ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"],
  });
  const { container } = render(<Home />);
  await screen.findByRole("button", { name: "x86_64-unknown-linux-gnu" });
  // The text that a user would copy, after syntax highlighting.
  // eslint-disable-next-line testing-library/no-container, testing-library/no-node-access
  const blocks = Array.from(container.querySelectorAll("pre code"));
  expect(blocks).toHaveLength(3);
  return blocks;
};

const ORIGINS = [
  "http://crates.registry",
  "https://crates.registry",
  "http://192.0.2.10:5000",
  "https://crates.registry:8443",
];

test.each(ORIGINS)("the cargo config for %s is valid", async (origin) => {
  const [, cargo] = await renderAt(`${origin}/#/`);
  // The parser rejects a table that is defined twice, as Cargo does.
  expect(parse(cargo.textContent!)).toEqual({
    source: {
      "crates-registry": { registry: `${origin}/git/index` },
      "crates-registry-sparse": { registry: `sparse+${origin}/index/` },
      "crates-io": { "replace-with": "crates-registry" },
    },
  });
});

test("the sparse index is used after the change that the comment describes", async () => {
  const [, cargo] = await renderAt("https://crates.registry/");
  const text = cargo.textContent!;
  const [, name] = text.match(/^# To use the sparse index .* "(.+)"\.$/m)!;
  const { source } = parse(
    text.replace(/^replace-with = .*$/m, `replace-with = "${name}"`)
  ) as any;
  expect(source[source["crates-io"]["replace-with"]].registry).toBe(
    "sparse+https://crates.registry/index/"
  );
});

test("the cargo config is for config.toml and overwrites nothing", async () => {
  const [, cargo] = await renderAt("http://crates.registry/");
  expect(screen.getByText("~/.cargo/config.toml")).toBeInTheDocument();
  expect(cargo.textContent).not.toMatch(/cat|EOT|>/);
});

test.each(ORIGINS)("the rustup commands use %s", async (origin) => {
  const [rustup, , init] = await renderAt(`${origin}/#/`);
  expect(rustup.textContent).toBe(
    `echo "export RUSTUP_DIST_SERVER=${origin}" >> ~/.bashrc\n` +
      `echo "export RUSTUP_UPDATE_ROOT=${origin}/rustup" >> ~/.bashrc\n` +
      "source ~/.bashrc"
  );
  expect(init.textContent).toContain(
    `wget ${origin}/rustup/dist/x86_64-unknown-linux-gnu/rustup-init\n`
  );
  fireEvent.click(
    screen.getByRole("button", { name: "x86_64-unknown-linux-gnu" })
  );
  fireEvent.click(await screen.findByText("aarch64-apple-darwin"));
  expect(init.textContent).toContain(
    `wget ${origin}/rustup/dist/aarch64-apple-darwin/rustup-init\n`
  );
});
