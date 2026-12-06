Use this once NodeSpace can be reached, when the user wants it set up for their agents: which coding agents have the NodeSpace skill, a desktop chat app connected, the default database, or a code checkout linked to its software project. Reaching NodeSpace for the first time is not part of it: the app's first launch does that.

Do the steps the user asked for, in this order. When they asked to set NodeSpace up in general, go through all of them.

ASK BEFORE EVERY CHANGE: a step that installs something, writes another program's configuration, or changes NodeSpace's settings or records waits for the user's yes. Say what it will do and which file or record it changes, then ask. <!-- include: setup-ask-first --> A step the user declines is skipped and its target left as it was.

WHERE A COMMAND CANNOT RUN, such as in a desktop chat whose NodeSpace tool runs only the graph commands, give the user the command to run in a terminal and read what they paste back, and ask them for the repository address and the checkout's folder.

STEP 1, SEE WHICH CODING AGENTS HAVE THE SKILL: <!-- include: setup-agents-status --> Tell the user which agents have it and which are on this machine without it.

STEP 2, INSTALL THE SKILL FOR AN AGENT WITHOUT IT, when step 1 found one and the user says yes: <!-- include: setup-agents-install -->

STEP 3, CONNECT A DESKTOP CHAT APP, only when the user asks for it: a chat with no shell, such as the Claude Desktop chat, reaches NodeSpace through one tool that NodeSpace adds to that app's configuration file. <!-- include: setup-desktop-client -->

STEP 4, CHOOSE THE DEFAULT DATABASE: the default is the database every agent and command uses when none is named. <!-- include: setup-default-database -->

STEP 5, LINK A CHECKOUT TO ITS SOFTWARE PROJECT: a coding agent finds the project of the code it works in by the repository that code was cloned from, matched against the repository link of a software project. Without that link it sees no project, and none of the project's work or standards reach it. <!-- include: setup-link-find --> When one project matches, set its repository and the checkout's path once the user says yes. When none does, offer to create the project with them. When several do, ask which one. <!-- include: setup-link-write --> The next coding session in that checkout shows the project.

WHEN DONE: tell the user what was set up, and what was declined or left as it was.
