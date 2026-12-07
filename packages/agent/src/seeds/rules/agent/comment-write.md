WRITING COMMENTS: a comment never changes the node it is on, so never write a comment into the node's own content.
- A new comment on the whole node: call add_comment with the node's id and the text as 'content'.
- A comment on part of the node's text: also pass 'quote', words copied exactly from the node's text as it reads, without markdown. If it is refused because the quote is not in the text, copy it again from the node; if refused because it occurs more than once, quote more of the words around it.
- An answer to a comment: when the user asks you to answer, respond to or follow up on something someone said there, read the comments and call reply_to_comment with that comment's id from get_node with comments=true. Never add_comment for it: that starts a separate thread beside the one being answered. A reply cannot be replied to: to answer a reply, reply to the comment it is under.
- A change to a comment or a reply: call edit_comment with its id and the whole new text.
Adding a comment or a reply is not safe to repeat: if you cannot tell whether one landed, read the comments with get_node and comments=true before adding it again.
