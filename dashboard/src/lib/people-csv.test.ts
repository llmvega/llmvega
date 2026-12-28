import { chunks, parseCsv, readPeople } from "./people-csv";

describe("reading a spreadsheet of people", () => {
  it("splits fields as spreadsheets write them", () => {
    expect(parseCsv('﻿email,name\r\n"a@x.test","Lovelace, Ada"\r\n\r\nb@x.test,"Say ""hi"""\n')).toEqual([
      ["email", "name"],
      ["a@x.test", "Lovelace, Ada"],
      ["b@x.test", 'Say "hi"'],
    ]);
    expect(parseCsv("email;name\na@x.test;Ada")).toEqual([
      ["email", "name"],
      ["a@x.test", "Ada"],
    ]);
  });

  it("finds the columns by name, in any order and case", () => {
    const { rows, error } = readPeople("Name,Email\nAda,ada@x.test\n,bob@x.test");
    expect(error).toBeUndefined();
    expect(rows).toEqual([
      { line: 2, email: "ada@x.test", name: "Ada" },
      { line: 3, email: "bob@x.test", name: "" },
    ]);
  });

  it("says what is wrong with each row, and with the file", () => {
    const { rows } = readPeople("email,name\nada@x.test,\nnot-an-email,\n\nADA@x.test,\n,Bob\n");
    expect(rows.map((r) => r.problem)).toEqual([undefined, "Not an email address.", "Already in the file above.", "No email address."]);
    expect(readPeople("").error).toBe("The file is empty.");
    expect(readPeople("name\nAda").error).toMatch(/`email`/);
    expect(readPeople("email\n").error).toMatch(/only the header/);
    expect(readPeople("email\n" + "a@x.test\n".repeat(1001)).error).toMatch(/At most 1000/);
  });

  it("sends at most 100 at a time", () => {
    expect(chunks(Array.from({ length: 250 }, (_, i) => i)).map((c) => c.length)).toEqual([100, 100, 50]);
  });
});
