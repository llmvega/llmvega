// Reading a spreadsheet of people to add: a header row naming an `email` column (and optionally
// `name`), then one person a row. Quoted fields, doubled quotes, commas or semicolons, and a
// byte-order mark are all handled, as spreadsheets export them.

/** The most people one import takes; the gateway is sent them 100 at a time. */
export const MAX_PEOPLE = 1000;
/** As many as the gateway takes in one call (`users:batchCreate`). */
export const BATCH = 100;

export interface PersonRow {
  /** The row's line in the file, counting the header as 1, to point at in messages. */
  line: number;
  email: string;
  name: string;
  /** Why the row cannot be added, if it cannot. */
  problem?: string;
}

export interface ReadPeople {
  rows: PersonRow[];
  /** Why the file as a whole cannot be read, if it cannot. */
  error?: string;
}

/** Splits CSV text into rows of fields. */
export function parseCsv(text: string): string[][] {
  const src = text.replace(/^﻿/, "");
  const firstLine = src.split(/\r?\n/, 1)[0] ?? "";
  // A spreadsheet set to a locale with decimal commas exports with semicolons.
  const sep = !firstLine.includes(",") && firstLine.includes(";") ? ";" : ",";
  const rows: string[][] = [];
  let row: string[] = [];
  let field = "";
  let quoted = false;
  for (let i = 0; i < src.length; i++) {
    const c = src[i]!;
    if (quoted) {
      if (c === '"' && src[i + 1] === '"') {
        field += '"';
        i++;
      } else if (c === '"') {
        quoted = false;
      } else {
        field += c;
      }
    } else if (c === '"' && field === "") {
      quoted = true;
    } else if (c === sep) {
      row.push(field);
      field = "";
    } else if (c === "\n" || c === "\r") {
      if (c === "\r" && src[i + 1] === "\n") i++;
      row.push(field);
      rows.push(row);
      row = [];
      field = "";
    } else {
      field += c;
    }
  }
  if (field !== "" || row.length) {
    row.push(field);
    rows.push(row);
  }
  return rows.filter((r) => r.some((f) => f.trim() !== ""));
}

const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

/** The people in a CSV file, each with what is wrong with it, if anything. */
export function readPeople(text: string): ReadPeople {
  const rows = parseCsv(text);
  if (!rows.length) return { rows: [], error: "The file is empty." };
  const header = rows[0]!.map((h) => h.trim().toLowerCase());
  const emailAt = header.findIndex((h) => h === "email" || h === "email address" || h === "e-mail");
  if (emailAt < 0) return { rows: [], error: "The first row must name the columns, one of them `email`." };
  const nameAt = header.findIndex((h) => h === "name" || h === "full name");
  const body = rows.slice(1);
  if (!body.length) return { rows: [], error: "There is nobody in it, only the header row." };
  if (body.length > MAX_PEOPLE) return { rows: [], error: `At most ${MAX_PEOPLE} people at a time; this has ${body.length}.` };
  const seen = new Set<string>();
  return {
    rows: body.map((r, i) => {
      const email = (r[emailAt] ?? "").trim();
      const name = nameAt >= 0 ? (r[nameAt] ?? "").trim() : "";
      const line = i + 2;
      const key = email.toLowerCase();
      let problem: string | undefined;
      if (!email) problem = "No email address.";
      else if (!EMAIL.test(email)) problem = "Not an email address.";
      else if (seen.has(key)) problem = "Already in the file above.";
      else if (name.length > 200) problem = "The name is longer than 200 characters.";
      seen.add(key);
      return { line, email, name, ...(problem ? { problem } : {}) };
    }),
  };
}

/** Splits a list into pieces of at most `size`. */
export function chunks<T>(items: T[], size = BATCH): T[][] {
  const out: T[][] = [];
  for (let i = 0; i < items.length; i += size) out.push(items.slice(i, i + size));
  return out;
}
